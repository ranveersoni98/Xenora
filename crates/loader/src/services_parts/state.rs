/// Launch state that owns the process until deferred execution completes.
/// A zero standard handle selects inherited wiring.
pub(crate) struct PendingChild {
    pub argv: Vec<String>,
    process: Arc<ChildProcess>,
    standard_handles: [u64; 3],
    /// An explicit `lpEnvironment` block, or none for the inheritance the
    /// child state's clone of the parent's environment already provides.
    pub environment: Option<Vec<(String, String)>>,
}

/// A value that owns a whole 128-byte coherence granule.
///
/// Apple Silicon's cache line and coherence granule are 128 bytes
/// (`sysctl hw.cachelinesize`; Apple Tech Talk 110147,
/// <https://developer.apple.com/videos/play/tech-talks/110147/>), while
/// `crossbeam_utils::CachePadded` only pads to 64 on aarch64. Wrapping a hot
/// atomic in this type keeps unrelated writers from invalidating the line that
/// holds a neighbouring mutex or counter.
///
/// The wrapper derefs to the inner value, so callers keep using
/// `.load`/`.fetch_add`/`.store` unchanged, and `&field` coerces to the inner
/// reference where a plain `&AtomicU64` is expected.
#[repr(align(128))]
pub struct CoherenceLine<T>(pub T);

impl<T> std::ops::Deref for CoherenceLine<T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.0
    }
}

impl<T: Default> Default for CoherenceLine<T> {
    fn default() -> Self {
        Self(T::default())
    }
}

/// Number of independent last-error shards. Each guest TEB belongs to
/// exactly one shard, so two guest threads only contend when their TEBs hash
/// together, and no service call ever takes a process-wide last-error lock.
const LAST_ERROR_SHARDS: usize = 64;

// The shard index keeps the top bits of a multiplied TEB, so the count must
// be a power of two greater than one.
const _: () = assert!(LAST_ERROR_SHARDS.is_power_of_two() && LAST_ERROR_SHARDS > 1);

/// One shard of the per-TEB last-error table.
///
/// The guest last-error value belongs to a thread, not to the process, and
/// nearly every service call touches it. Keeping every TEB in one map made
/// every call acquire the same global mutex. Sharding keeps the exact
/// guest-visible semantics (one value per TEB, zero means absent, a retired
/// TEB starts clean) while spreading concurrent guest threads over
/// independent locks. It must stay a shared table, not thread-local
/// storage: the scheduler may run one guest thread's slices on different
/// host threads, and a value set in one slice must be visible in the next.
#[derive(Default)]
#[repr(align(128))]
struct LastErrorShard {
    errors: Mutex<BTreeMap<u64, u32>>,
}

// Each shard starts on its own 128-byte granule and spans whole granules, so
// no two shards share a cache line even though the map and mutex are only a
// few dozen bytes. The 64 shards therefore occupy 8 KiB, not the ~2 KiB an
// unpadded array would.
const _: () = {
    assert!(std::mem::align_of::<LastErrorShard>() == 128);
    assert!(std::mem::size_of::<LastErrorShard>() % 128 == 0);
    assert!(std::mem::size_of::<LastErrorShard>() * LAST_ERROR_SHARDS >= 8192);
};

impl LastErrorShard {
    /// Shard of `teb`. TEBs are page-aligned and usually sequential, so the
    /// low address bits barely vary; a multiply-shift of the whole value
    /// spreads them over the shards instead.
    fn of(teb: u64) -> usize {
        const MULTIPLIER: u64 = 0x9E37_79B9_7F4A_7C15;
        (teb.wrapping_mul(MULTIPLIER) >> (64 - LAST_ERROR_SHARDS.trailing_zeros())) as usize
    }
}

impl ServicesState {
    /// Diagnostic: the host address of the waitable object named by
    /// `handle`, when that handle names one. It is the same identity a
    /// parked thread's wait summary prints (`o0=<ptr>`), so a wait-manager
    /// slot's event handle can be matched to the thread parked on it.
    ///
    /// Takes the object table with `try_lock` on purpose: the caller may
    /// already hold the thread table, and the established order is objects
    /// then threads (`SetEvent` takes the object, then wakes through the
    /// thread table). A contended table yields `None` instead of blocking
    /// or inverting that order.
    pub(crate) fn try_waitable_address(&self, handle: u64) -> Option<u64> {
        let objects = self.objects.try_lock().ok()?;
        match objects.handles.get(&handle) {
            Some(crate::services::GuestObject::Waitable { state, .. }) => {
                Some(Arc::as_ptr(state) as u64)
            }
            _ => None,
        }
    }
}

pub struct ServicesState {
    pub clock: Arc<dyn Clock>,
    clock_origin: u64,
    pub process_id: u32,
    /// BLAKE3 hex of the main executable, recorded once at image load.
    /// The engagement diagnostic uses it to select per-build offsets.
    build_hash: OnceLock<String>,
    /// Latest account-picker engagement detection (see
    /// [`crate::engagement`]). Read by the controller's menu gate.
    engagement: AtomicBool,
    priority_boost_disabled: AtomicBool,
    pub thread_id: u32,
    /// Characteristics the guest is told it runs on. These are simulated and
    /// independent of the host; see [`sysinfo::HostCapabilities`] for the host.
    pub guest_profile: sysinfo::GuestSystemProfile,
    /// Kernel objects and the synthetic drive. Behind an Arc so a spawned
    /// child process shares the one machine-wide filesystem with its parent
    /// while every other piece of process state is its own.
    objects: Arc<Mutex<ObjectState>>,
    windows: Arc<Mutex<user32::WindowState>>,
    provisioned_modules: Mutex<Option<Arc<crate::module_store::ProvisionedModuleStore>>>,
    /// Per-guest-thread last-error values, sharded by TEB (see
    /// [`LastErrorShard`]).
    last_errors: [LastErrorShard; LAST_ERROR_SHARDS],
    error_mode: Mutex<u32>,
    /// The mode reported by AreFileApisANSI. The synthetic drive keeps its
    /// UTF-8 narrow paths in either mode.
    file_apis_ansi: AtomicBool,
    crt_arguments: Mutex<crt_arguments::CrtArguments>,
    /// Live guest `_create_locale` handles and their bounded encoding choice.
    pub(crate) crt_format_locales: Mutex<BTreeMap<u64, crt_format::GuestEncoding>>,
    console: Mutex<ConsoleState>,
    /// The COM apartment of each guest thread and the task allocator.
    com: Mutex<com::Com>,
    com_providers: Mutex<std::collections::BTreeMap<[u8; 16], com_provider::Entry>>,
    com_fixture: Mutex<com_fixture::Fixture>,
    pub(crate) cabinet: Mutex<cabinet::CabinetState>,
    runtime_dll_provider: Mutex<gaming_runtime::RuntimeDllProviderSlot>,
    pub(crate) com_ext: Mutex<com_ext::ComExt>,
    pub(crate) oleauto: Mutex<oleauto::OleAuto>,
    pub(crate) network: Mutex<network::Network>,
    pub(crate) eventing: Mutex<eventing::Eventing>,
    phoenix_wnf: Mutex<BTreeMap<u64, (u32, Vec<u8>)>>,
    phoenix_providers: Mutex<phoenix_provider_services::Providers>,
    phoenix_certificates: Mutex<phoenix_cert_wnf::Certificates>,
    phoenix_wnf_subscriptions: Mutex<phoenix_cert_wnf::Subscriptions>,
    phoenix_dialog: Mutex<Option<phoenix_final_services::DialogHandler>>,
    pub(crate) winrt: Mutex<winrt::WinRt>,
    startup: Mutex<startup_info::StartupState>,
    synch: Mutex<synch::Synch>,
    crt_streams: Mutex<crt_streams::StandardStreams>,
    /// Process-local winpthreads key values and default mutex ownership.
    pub(crate) pthreads: Mutex<static_cxx::Pthreads>,
    guest_registry: Mutex<registry::GuestRegistry>,
    /// Lazy guest cells for the four codecvt locale identifiers.
    codecvt_ids: Mutex<[Option<u64>; 4]>,
    /// Lazy guest lock slots shared by the MSVC lock services.
    /// The live SAFER level handles of the process, as the handle lifecycle
    /// the level services model in the process table.
    /// Lazy guest lock slots shared by the MSVC lock services.
    /// The live SAFER level handles of the process, as the handle lifecycle
    /// the level services model in the process table.
    /// The shared scan position of `strtok`, one per CRT instance exactly as
    /// the CRT documents — the reason the CRT later grew `strtok_s`.
    /// Lazy guest lock slots shared by the MSVC lock services.
    /// The live SAFER level handles of the process, as the handle lifecycle
    /// the level services model in the process table.
    /// Lazy guest lock slots shared by the MSVC lock services.
    /// The live cryptographic provider tokens of the process, as a token
    /// lifecycle in the process table exactly as the API models it.
    /// Lazy guest lock slots shared by the MSVC lock services.
    /// The live SAFER level handles of the process, as the handle lifecycle
    /// the level services model in the process table.
    /// Lazy guest lock slots shared by the MSVC lock services.
    /// The live SAFER level handles of the process, as the handle lifecycle
    /// the level services model in the process table.
    /// The shared scan position of `strtok`, one per CRT instance exactly as
    /// the CRT documents — the reason the CRT later grew `strtok_s`.
    /// Lazy guest lock slots shared by the MSVC lock services.
    /// The live SAFER level handles of the process, as the handle lifecycle
    /// the level services model in the process table.
    /// Lazy guest lock slots shared by the MSVC lock services.
    /// The private backing heap behind the movable local-memory handles,
    /// shared with the public heap services so they never accept it.
    pub(crate) local_heap_backing: Arc<std::sync::atomic::AtomicU64>,
    /// The lazy private heap owning the narrow environment-block copies, so
    /// neither the wide release nor a process-heap free can release them.
    pub(crate) narrow_environment_heap: Mutex<Option<u64>>,
    pub(crate) crypto_providers: Mutex<advapi::CryptoProviders>,
    /// The legacy CRT's `rand` seeds per thread, independent of the UCRT's —
    /// the two libraries are separate CRT instances on Windows.
    pub(crate) crt_rand_legacy: crt_legacy::RandState,
    /// The UCRT's `rand` seeds per thread.
    pub(crate) crt_rand_ucrt: crt_legacy::RandState,
    /// The legacy CRT's file creation mask: state without effect today,
    /// which is what makes `_umask` partial.
    pub(crate) crt_umask: Mutex<u64>,
    /// The live CNG random-generation provider tokens of the process. The
    /// token values come from a machine-wide atomic so a handle from one
    /// process can never equal a handle in another's table.
    pub(crate) cng: Mutex<advapi::CngState>,
    pub(crate) crt_strtok_position: Mutex<u64>,
    pub(crate) safer_levels: Mutex<advapi::SaferLevels>,
    pub(crate) msvc_lockit_slots: Mutex<Option<u64>>,
    /// Per-process locale and sparse iostream state.
    pub(crate) msvc_locale_shared: msvc_locale::Shared,
    pub(crate) msvc_ios_storage: Arc<msvc_ios_storage::Storage>,
    /// The MSVC classic ctype canonical table fallback, lazily allocated in
    /// guest memory exactly as the handwritten provider allocated it.
    pub(crate) msvc_ctype_canonical: Mutex<Option<u64>>,
    /// The MSVC ios_base::Init machinery: the initialization count cell and
    /// the two standard ostream object slots, lazily allocated in guest
    /// memory exactly as the handwritten providers allocated them. The
    /// ostream slots are shared Arc-wise with the still-handwritten flush
    /// and write registrations until those migrate in turn.
    pub(crate) ios_init_count: Mutex<Option<u64>>,
    pub(crate) msvc_standard_ostreams: Arc<Mutex<[Option<u64>; 2]>>,
    crt_clock: Mutex<crt_clock::ClockServices>,
    pub(crate) threads: Mutex<threads::ThreadTable>,
    pub(crate) hooks: Arc<threads::SchedulerHooks>,
    /// Hybrid word wake (`XENORA_THREADS=host`): TEBs whose parked futex
    /// word really changed. The resume path completes such a wait without
    /// consuming a semaphore count, because the guest's own post-wake
    /// recheck (the futex manager's design) decides what happens next.
    /// Empty on the cooperative default.
    pub(crate) word_woken: Mutex<std::collections::BTreeSet<u64>>,
    /// Functions registered with `atexit`, run in reverse order by `_cexit`.
    atexit: Mutex<Vec<u64>>,
    exe_tls_exit: Mutex<(bool, Option<u64>)>,
    /// The process environment the kernel32 services maintain, insertion
    /// ordered with the original name casing preserved. Lookups are
    /// case-insensitive, as the Windows environment is. Starts empty: no
    /// host variable passes through. The C runtime's `_environ` does not
    /// follow it, which is the real Windows behaviour: the CRT keeps its own
    /// copy, and only `_putenv` would update that one.
    pub(crate) environment: Mutex<Vec<(String, String)>>,
    /// The C runtime's own environment copy, separate from the kernel32
    /// block as it is on Windows: only `_putenv` writes it, and `getenv`
    /// reads it. Each entry is the variable's original name casing and the
    /// guest address of the CRT-owned `NAME=VALUE` string copy.
    pub(crate) crt_environment: Mutex<Vec<(String, u64)>>,
    /// The entry executable's image bytes, kept so a `_spawnve` of the
    /// program itself can load the child without the host file. Set once by
    /// the runner before the run; empty in tests that never spawn.
    spawn_image: Mutex<Option<(String, Arc<Vec<u8>>)>>,
    /// Finished `_P_NOWAIT` children by synthetic process handle: the child
    /// ran to completion inside the spawn, so the handle only ever waits on
    /// a status already known.
    spawn_children: Mutex<BTreeMap<u64, u32>>,
    /// Microsoft STL condition notifications registered for thread exit,
    /// in registration order. See `msvc_xnotify`.
    pub(crate) exit_notifications: Mutex<Vec<msvc_xnotify::ExitNotification>>,
    /// `CreateProcess` children not yet run: the machine has no concurrent
    /// processes, so the child executes when the parent waits on it - the
    /// point where the synchronous world can no longer proceed without it.
    /// The spec is everything the execution needs, captured at creation.
    pub(crate) pending_children: Mutex<BTreeMap<u32, PendingChild>>,
    /// Emulated thread-local storage: the block each guest thread owns for
    /// each thread-local variable, keyed by the guest thread and then by the
    /// address of the variable's descriptor.
    pub(crate) emutls: Mutex<BTreeMap<u64, BTreeMap<u64, u64>>>,
    /// Itanium C++ ABI guard variables for thread-safe function-local statics.
    pub(crate) cxx_guards: Mutex<cxx_abi::GuardTable>,
    /// The status the guest process exited with. Set once.
    exit_status: Mutex<Option<u32>>,
    shutdown_status: Mutex<Option<u32>>,
    /// How many process write-barrier points the guest has requested. It is
    /// Xenora's observable record of `FlushProcessWriteBuffers`, not a model
    /// of an interprocessor interrupt or other hardware write queues.
    pub(crate) process_barrier_epoch: AtomicU64,
    // A spawned child shares the machine-wide object table: its exit must
    // not wipe objects the parent and siblings still reference. The root
    // process owns the table and closes everything when it ends.
    shares_object_table: bool,
    crt_startup: Mutex<crt_startup::CrtStartup>,
    winhttp: Mutex<winhttp::WinHttpHandles>,
    messages202: Mutex<win32_compat_batch202::Messages202>,
    tokens208: Mutex<win32_compat_batch208::Tokens208>,
    providers212: Mutex<win32_compat_batch212::Providers212>,
    rpc213: Mutex<win32_compat_batch213::Rpc213>,
    xinput: Mutex<xinput::Slots>,
    pub(crate) xusers: Mutex<xuser::XUsers>,
    pub(crate) xgamesaves: Mutex<xgamesave::XGameSaves>,
    xinput_enabled: AtomicBool,
    winsock: Mutex<winsock::Winsock>,
    task_fixture: Mutex<task_fixture::TaskFixture>,
    platform_fixture: Mutex<platform_fixture::PlatformFixture>,
    gdk_queues: Mutex<gdk_queue::QueueHandles>,
    xasync_ops: Mutex<xasync::AsyncOperations>,
    gdk_queue_changed: Condvar,
    winsock_changed: Condvar,
    threadpool: Mutex<threadpool::ThreadpoolState>,
    pub next_alloc_addr: CoherenceLine<AtomicU64>,
    /// DirectStorage drain outcomes, cumulative (`[DS-DRAIN]` semantics:
    /// completed copies; failed copies and queued failures, abort
    /// cancellations excluded). Read by the scheduler milestone line.
    pub(crate) storage_completed: CoherenceLine<AtomicU64>,
    pub(crate) storage_failed: CoherenceLine<AtomicU64>,
    /// Cumulative `BinkOpen`/`BinkOpenWithOptions` invocations against the
    /// fallback Bink fixture, counted per call before the open is attempted.
    /// Read by the scheduler milestone line.
    pub(crate) bink_open_calls: CoherenceLine<AtomicU64>,
    pub graphics: Arc<Mutex<crate::graphics::GraphicsContext>>,
    /// The WASAPI endpoint objects of the guest process.
    wasapi: Mutex<wasapi::Wasapi>,
    /// The XAudio2 objects of the guest process.
    xaudio2: Mutex<xaudio2::XAudio2>,
    /// Static TLS templates of the initial package images, captured once the
    /// package preparation assigns the process-global indexes. Every created
    /// worker replicates them into independent per-thread storage; empty in
    /// synthetic startup and module-free runs.
    static_tls_templates: std::sync::Arc<Mutex<Vec<crate::module_tls::StaticTlsTemplate>>>,
    package_session_active: std::sync::atomic::AtomicBool,
}

// Each hot counter is 128-byte aligned and therefore occupies its own
// coherence granule: a writer of one can no longer invalidate the line that
// holds another counter or the neighbouring mutexes.
const _: () = {
    use std::mem::offset_of;
    const fn granule(offset: usize) -> usize {
        offset / 128
    }
    assert!(offset_of!(ServicesState, next_alloc_addr) % 128 == 0);
    assert!(offset_of!(ServicesState, storage_completed) % 128 == 0);
    assert!(offset_of!(ServicesState, storage_failed) % 128 == 0);
    assert!(offset_of!(ServicesState, bink_open_calls) % 128 == 0);
    assert!(
        granule(offset_of!(ServicesState, next_alloc_addr))
            != granule(offset_of!(ServicesState, storage_completed))
    );
    assert!(
        granule(offset_of!(ServicesState, storage_completed))
            != granule(offset_of!(ServicesState, storage_failed))
    );
    assert!(
        granule(offset_of!(ServicesState, storage_failed))
            != granule(offset_of!(ServicesState, bink_open_calls))
    );
};

/// The console state: the mode bits round-tripping per handle and the
/// redirected standard handles, package 8 first part of #459. The defaults
/// are the fixed pseudo-handles of `services/console.rs`.
#[derive(Default)]
struct ConsoleState {
    input_handle: Option<u64>,
    output_handle: Option<u64>,
    error_handle: Option<u64>,
    input_mode: u32,
    output_mode: u32,
    initialized: bool,
    /// The console title as wide characters, empty until set. The narrow
    /// forms convert with the console code page, which is UTF-8.
    title: Vec<u16>,
}

impl ServicesState {
    /// Select the host root below which local XGameSave providers persist.
    ///
    /// This overrides the host's `XENORA_SAVE_ROOT` setting and never reads
    /// the guest environment. The root may be changed only while no save
    /// provider, container or update exists. Returns whether it was installed.
    pub fn set_save_root(&self, root: impl Into<std::path::PathBuf>) -> bool {
        let mut saves = self.xgamesaves.lock().expect("XGameSave state");
        if saves.has_open_objects() {
            return false;
        }
        saves.root = Some(root.into());
        true
    }

    /// Install fixture bytes as a synthetic drive file for witnesses that
    /// load content through the guest file services.
    pub fn install_drive_file(&self, path: &str, bytes: &[u8]) {
        self.objects
            .lock()
            .expect("guest object state")
            .install_drive_file(path, bytes);
    }

    /// Read the bytes of a synthetic drive file after a run, for witnesses
    /// whose guest saves an output that the harness then checks with code the
    /// guest did not use. Returns `None` for a path the guest never wrote.
    pub fn read_drive_file(&self, path: &str) -> Option<Vec<u8>> {
        cabinet::read_vfs_file(self, path)
    }

    pub(crate) fn threadpool(&self) -> &Mutex<threadpool::ThreadpoolState> {
        &self.threadpool
    }

    pub(crate) fn winsock(&self) -> std::sync::MutexGuard<'_, winsock::Winsock> {
        self.winsock.lock().expect("Winsock state")
    }

    /// Record the static TLS templates of the initial package images.
    /// Replacing an earlier batch is correct because a state object belongs
    /// to one package run at a time.
    pub(crate) fn set_static_tls_templates(
        &self,
        templates: Vec<crate::module_tls::StaticTlsTemplate>,
    ) {
        *self
            .static_tls_templates
            .lock()
            .expect("static TLS template state") = templates;
    }

    /// Install an initial package only into an otherwise empty TLS state.
    pub(crate) fn try_set_package_tls_templates(
        &self,
        templates: Vec<crate::module_tls::StaticTlsTemplate>,
    ) -> bool {
        use std::sync::atomic::Ordering;
        if self
            .package_session_active
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return false;
        }
        let mut current = self
            .static_tls_templates
            .lock()
            .expect("static TLS templates");
        if !current.is_empty() {
            self.package_session_active.store(false, Ordering::Release);
            return false;
        }
        *current = templates;
        true
    }

    pub(crate) fn release_package_session(&self) {
        self.package_session_active
            .store(false, std::sync::atomic::Ordering::Release);
    }

    /// The templates every created worker replicates, in package order.
    /// Shared handle to the replication list, for callback tasks that must
    /// withdraw templates when a load fails after publication.
    pub(crate) fn static_tls_templates_shared(
        &self,
    ) -> std::sync::Arc<Mutex<Vec<crate::module_tls::StaticTlsTemplate>>> {
        self.static_tls_templates.clone()
    }

    /// Append runtime-loaded module templates so workers created afterwards
    /// replicate correct static TLS storage. Publication ordering matches the
    /// catalog: templates appear only after the whole preparation succeeded.
    pub(crate) fn append_static_tls_templates(
        &self,
        templates: Vec<crate::module_tls::StaticTlsTemplate>,
    ) {
        self.static_tls_templates
            .lock()
            .expect("static TLS templates")
            .extend(templates);
    }

    /// Drop every template owned by one module image base, so workers created
    /// after an unload never replicate storage into released image memory.
    pub(crate) fn remove_static_tls_templates_for(&self, owner_base: u64) {
        self.static_tls_templates
            .lock()
            .expect("static TLS templates")
            .retain(|template| template.owner_base != owner_base || owner_base == 0);
    }

    pub(crate) fn static_tls_templates(&self) -> Vec<crate::module_tls::StaticTlsTemplate> {
        self.static_tls_templates
            .lock()
            .expect("static TLS template state")
            .clone()
    }
}

impl ConsoleState {
    fn handle(&mut self, kind: u32) -> Option<u64> {
        self.initialize();
        match kind {
            console::STD_INPUT => Some(self.input_handle.unwrap()),
            console::STD_OUTPUT => Some(self.output_handle.unwrap()),
            console::STD_ERROR => Some(self.error_handle.unwrap()),
            _ => None,
        }
    }

    fn initialize(&mut self) {
        if self.initialized {
            return;
        }
        self.input_handle = Some(console::INPUT_HANDLE);
        self.output_handle = Some(console::OUTPUT_HANDLE);
        self.error_handle = Some(console::ERROR_HANDLE);
        self.input_mode = console::DEFAULT_INPUT_MODE;
        self.output_mode = console::DEFAULT_OUTPUT_MODE;
        self.initialized = true;
    }
}

impl ServicesState {
    /// The main executable's BLAKE3 hex, once image load has recorded it.
    pub fn build_hash(&self) -> Option<&str> {
        self.build_hash.get().map(String::as_str)
    }

    /// Record the main executable's BLAKE3 hex. The first value wins, so a
    /// later load cannot silently retarget per-build offsets.
    pub fn set_build_hash(&self, hash: String) {
        let _ = self.build_hash.set(hash);
    }

    /// Whether the account-picker engagement screen was last detected as
    /// interactive.
    pub fn engagement(&self) -> bool {
        self.engagement.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Record the latest engagement detection result.
    pub fn set_engagement(&self, engaged: bool) {
        self.engagement
            .store(engaged, std::sync::atomic::Ordering::Relaxed);
    }
}

impl ServicesState {
    /// Record that `teb`'s parked futex word changed (hybrid mode).
    pub(crate) fn note_word_woken(&self, teb: u64) {
        self.word_woken
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(teb);
    }

    /// Take and clear the word-woken mark for `teb`.
    pub(crate) fn take_word_woken(&self, teb: u64) -> bool {
        self.word_woken
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&teb)
    }
}

impl ServicesState {
    pub fn new(clock: Arc<dyn Clock>) -> Self {
        let objects_clock = Arc::clone(&clock);
        Self {
            clock_origin: clock.performance_count(),
            clock,
            priority_boost_disabled: AtomicBool::new(false),
            process_id: 0x4100, // Synthetic process ID
            build_hash: OnceLock::new(),
            engagement: AtomicBool::new(false),
            thread_id: 0x4104, // Synthetic main thread ID
            guest_profile: sysinfo::GuestSystemProfile::default(),
            objects: {
                let objects = ObjectState {
                    clock: Some(objects_clock),
                    ..ObjectState::default()
                };
                Arc::new(Mutex::new(objects))
            },
            local_heap_backing: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            narrow_environment_heap: Mutex::new(None),
            crypto_providers: Mutex::new(advapi::CryptoProviders::default()),
            cng: Mutex::default(),
            crt_rand_legacy: crt_legacy::RandState::default(),
            crt_rand_ucrt: crt_legacy::RandState::default(),
            crt_umask: Mutex::new(0),
            crt_strtok_position: Mutex::new(0),
            safer_levels: Mutex::new(advapi::SaferLevels::default()),
            provisioned_modules: Mutex::new(None),
            last_errors: std::array::from_fn(|_| LastErrorShard::default()),
            error_mode: Mutex::new(0),
            file_apis_ansi: AtomicBool::new(true),
            crt_arguments: Mutex::default(),
            crt_format_locales: Mutex::default(),
            startup: Mutex::default(),
            synch: Mutex::default(),
            crt_streams: Mutex::default(),
            pthreads: Mutex::default(),
            guest_registry: Mutex::default(),
            codecvt_ids: Mutex::new([None; 4]),
            msvc_lockit_slots: Mutex::new(None),
            msvc_locale_shared: msvc_locale::shared_state(),
            msvc_ios_storage: msvc_ios_storage::Storage::new(),
            msvc_ctype_canonical: Mutex::new(None),
            ios_init_count: Mutex::new(None),
            msvc_standard_ostreams: Arc::new(Mutex::new([None; 2])),
            crt_clock: Mutex::default(),
            exit_notifications: Mutex::new(Vec::new()),
            console: Mutex::default(),
            com: Mutex::default(),
            com_providers: Mutex::default(),
            com_fixture: Mutex::default(),
            cabinet: Mutex::default(),
            runtime_dll_provider: Mutex::default(),
            com_ext: Mutex::default(),
            oleauto: Mutex::default(),
            network: Mutex::default(),
            eventing: Mutex::default(),
            phoenix_wnf: Mutex::default(),
            phoenix_providers: Mutex::default(),
            phoenix_certificates: Mutex::default(),
            phoenix_wnf_subscriptions: Mutex::default(),
            phoenix_dialog: Mutex::default(),
            winrt: Mutex::default(),
            threads: Mutex::default(),
            hooks: Arc::default(),
            word_woken: Mutex::default(),
            atexit: Mutex::default(),
            exe_tls_exit: Mutex::default(),
            environment: Mutex::default(),
            crt_environment: Mutex::default(),
            spawn_image: Mutex::new(None),
            spawn_children: Mutex::default(),
            pending_children: Mutex::default(),
            emutls: Mutex::default(),
            cxx_guards: Mutex::default(),
            exit_status: Mutex::default(),
            shutdown_status: Mutex::default(),
            process_barrier_epoch: AtomicU64::new(0),
            shares_object_table: false,
            crt_startup: Mutex::default(),
            winhttp: Mutex::default(),
            messages202: Mutex::default(),
            tokens208: Mutex::default(),
            providers212: Mutex::default(),
            rpc213: Mutex::default(),
            xinput: Mutex::default(),
            xusers: Mutex::default(),
            xgamesaves: Mutex::default(),
            xinput_enabled: AtomicBool::new(true),
            winsock: Mutex::default(),
            task_fixture: Mutex::default(),
            platform_fixture: Mutex::default(),
            gdk_queues: Mutex::default(),
            xasync_ops: Mutex::default(),
            gdk_queue_changed: Condvar::new(),
            winsock_changed: Condvar::new(),
            threadpool: Mutex::default(),
            next_alloc_addr: CoherenceLine(AtomicU64::new(0x0000_0002_0000_0000)), // 8GB guest heap
            storage_completed: CoherenceLine(AtomicU64::new(0)),
            storage_failed: CoherenceLine(AtomicU64::new(0)),
            bink_open_calls: CoherenceLine(AtomicU64::new(0)),
            windows: Arc::default(),
            graphics: Arc::new(Mutex::new(crate::graphics::GraphicsContext::new())),
            wasapi: Mutex::default(),
            xaudio2: Mutex::default(),
            static_tls_templates: std::sync::Arc::new(Mutex::default()),
            package_session_active: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// Consume the next 48 kHz stereo frames from started WASAPI render streams.
    pub fn drain_wasapi_pcm(&self, frames: usize) -> Vec<f32> {
        self.drain_wasapi_pcm_wide(frames)
            .into_iter()
            .map(|sample| sample.clamp(-f64::from(f32::MAX), f64::from(f32::MAX)) as f32)
            .collect()
    }

    pub(crate) fn drain_wasapi_pcm_wide(&self, frames: usize) -> Vec<f64> {
        self.wasapi.lock().expect("WASAPI state").drain(frames)
    }

    /// Whether a WASAPI render stream is currently started.
    pub fn has_started_wasapi(&self) -> bool {
        self.wasapi.lock().expect("WASAPI state").has_started()
    }

    /// The XAudio2 objects of the guest process.
    pub(crate) fn xaudio2(&self) -> std::sync::MutexGuard<'_, xaudio2::XAudio2> {
        self.xaudio2.lock().expect("XAudio2 state")
    }

    /// The diagnostics of the XAudio2 model.
    ///
    /// The counters describe the model only. They say nothing about audio
    /// that a guest would hear.
    pub fn xaudio2_diagnostics(&self) -> xenora_xaudio2::Diagnostics {
        self.xaudio2().runtime.diagnostics()
    }

    /// The counters of the XAudio2 calls the loader refused.
    pub fn xaudio2_call_diagnostics(&self) -> xaudio2::Diagnostics {
        self.xaudio2().diagnostics
    }

    /// The version argument a guest recorded when it created an engine.
    pub fn xaudio2_engine_version(&self, address: u64) -> Option<u32> {
        self.xaudio2()
            .objects
            .get(&address)
            .map(|object| object.version)
    }
    /// Give a hosted C program the arguments its `main` receives in `argv`,
    /// program name first. Call it before running the guest: the C runtime's
    /// startup code builds `argv` once, and a call after that, or after the
    /// guest has read its command line, is refused.
    ///
    /// The strings reach the guest as their bytes; no code page is applied.
    /// A host that never calls this gives the program one argument, the empty
    /// string. An empty slice gives it none.
    /// Give a hosted C program the bytes it reads from `stdin`, before the
    /// run. Text mode is applied when they are stored: CR LF pairs become
    /// one line feed. Calling it after the guest started has no effect on
    /// what it already read, so hosts should call it before running.
    /// Admit the closed-world provisioned module store for runtime loading.
    /// The host calls this once before execution; `LoadLibrary` never turns a
    /// guest string into a host path, it only ever names one of these images.
    pub fn set_provisioned_modules(&self, store: crate::module_store::ProvisionedModuleStore) {
        *self
            .provisioned_modules
            .lock()
            .expect("provisioned modules") = Some(Arc::new(store));
    }

    /// The provisioned module store, if the host admitted one.
    pub(crate) fn provisioned_modules(
        &self,
    ) -> Option<Arc<crate::module_store::ProvisionedModuleStore>> {
        self.provisioned_modules
            .lock()
            .expect("provisioned modules")
            .clone()
    }

    pub fn set_standard_input(&self, bytes: &[u8]) {
        self.crt_streams().set_input(bytes);
    }

    pub fn set_program_arguments(&self, arguments: &[&str]) -> Result<(), ProgramArgumentsError> {
        self.crt_arguments().supply(arguments)
    }

    pub(crate) fn crt_arguments(&self) -> std::sync::MutexGuard<'_, crt_arguments::CrtArguments> {
        self.crt_arguments.lock().expect("program arguments")
    }

    /// Keep the entry executable's image bytes for a later `_spawnve` of the
    /// program itself. The runner calls this once before the run. The image
    /// is provisioned into the synthetic drive at the same time, because it
    /// honestly exists in the guest world: a CRT that probes the module path
    /// with `GetFileAttributesEx`, as the win32 fork emulation does before
    /// re-executing the program, or one that reads the image bytes, sees
    /// exactly what was started. Provisioning is all-or-nothing inside the
    /// drive's ordinary bounds: an image that does not fit stays absent
    /// rather than truncated, which would answer reads wrongly.
    pub fn set_spawn_image(&self, name: &str, bytes: &[u8]) {
        *self.spawn_image.lock().expect("spawn image") =
            Some((name.to_owned(), Arc::new(bytes.to_vec())));
        if let Some(key) = ObjectState::drive_path(name.as_bytes()) {
            let mut objects = self.objects.lock().expect("guest object state");
            if objects.drive_file_len(&key).is_none()
                && objects.drive_create(&key)
                && objects.drive_write(&key, 0, bytes) != Some(true)
            {
                objects.drive_remove(&key);
            }
        }
    }

    /// The kept entry image, when the runner stored one.
    pub(crate) fn spawn_image(&self) -> Option<Arc<Vec<u8>>> {
        self.spawn_image
            .lock()
            .expect("spawn image")
            .as_ref()
            .map(|(_, bytes)| Arc::clone(bytes))
    }

    /// Register a finished `_P_NOWAIT` child, returning its synthetic
    /// process handle. Public for the integration tests that dispatch the
    /// wait services directly, exactly as `set_spawn_image` is public for
    /// the spawn fixtures.
    pub fn finish_spawn_child(&self, status: u32) -> u64 {
        // The child becomes a real object-table handle: waitable, closeable
        // and re-openable through OpenProcess like any Windows process.
        let mut objects = self.objects.lock().expect("guest object state");
        // At the object-table cap the fallback number keeps the CRT wait
        // working, one machine-limit over the documented count.
        let handle = objects.next_handle().unwrap_or(0x5100);
        objects.insert_child_process(handle, status, true);
        self.spawn_children
            .lock()
            .expect("spawn children")
            .insert(handle, status);
        handle
    }

    /// Collect a finished child, as `waitpid`/`_cwait` do: the status, once,
    /// or nothing when the handle is not a child of this process.
    pub(crate) fn collect_spawn_child(&self, handle: u64) -> Option<u32> {
        self.spawn_children
            .lock()
            .expect("spawn children")
            .remove(&handle)
    }

    /// The file name the kept image was loaded as, for the spawn match.
    pub(crate) fn spawn_image_name(&self) -> String {
        self.spawn_image
            .lock()
            .expect("spawn image")
            .as_ref()
            .map(|(name, _)| name.clone())
            .unwrap_or_default()
    }

    /// Append a finished child's captured output to this process's own
    /// capture, as inherited standard handles would have produced it. The
    /// parent was suspended for the whole `_P_WAIT`, so nothing interleaves;
    /// stderr follows stdout here only because the two captures are separate.
    pub(crate) fn forward_child_output(&self, stdout: &[u8], stderr: &[u8]) {
        let mut streams = self.crt_streams();
        streams.console_write(false, stdout);
        streams.console_write(true, stderr);
    }

    /// The process state of a spawned child: everything a process owns is
    /// fresh, except the machine-wide filesystem and kernel object table,
    /// which the child shares with its parent, and the clock, which is the
    /// one machine clock. The environment and the current directory copy at
    /// spawn time, as they do on Windows; either process changing its own
    /// afterwards does not move the other's.
    pub(crate) fn child_for_spawn(&self) -> Arc<Self> {
        // The machine-wide filesystem and object table is the parent's own:
        // files the parent wrote are visible to the child and vice versa.
        Arc::new(ServicesState {
            objects: Arc::clone(&self.objects),
            provisioned_modules: Mutex::new(
                self.provisioned_modules
                    .lock()
                    .expect("provisioned modules")
                    .clone(),
            ),
            environment: Mutex::new(
                self.environment
                    .lock()
                    .expect("process environment")
                    .clone(),
            ),
            // The CRT descriptor wiring inherits, as a `_spawnve` child's
            // does on Windows: the pipes the parent created are the child's
            // own descriptors, which the shell redirection needs.
            crt_streams: Mutex::new(self.crt_streams().inherit_for_spawn()),
            guest_registry: Mutex::default(),
            // The image travels too: a spawn child is itself able to spawn,
            // as any Windows process is. Without it a shell re-executed as a
            // child could not run another command of its own multi-call
            // binary, which is exactly the nested `sh` case.
            spawn_image: Mutex::new(self.spawn_image.lock().expect("spawn image").clone()),
            shares_object_table: true,
            ..ServicesState::new(Arc::clone(&self.clock))
        })
    }

    pub(crate) fn xinput_input_enabled(&self) -> bool {
        self.xinput_enabled.load(Ordering::Relaxed)
    }

    pub(crate) fn set_xinput_input_enabled(&self, enabled: bool) {
        self.xinput_enabled.store(enabled, Ordering::Relaxed);
    }

    pub(crate) fn file_apis_use_ansi(&self) -> bool {
        self.file_apis_ansi.load(Ordering::Relaxed)
    }

    pub(crate) fn set_file_apis_ansi(&self, ansi: bool) {
        self.file_apis_ansi.store(ansi, Ordering::Relaxed);
    }

    /// Exchange the process error mode, returning the previous one. The
    /// mode controls error dialogs that do not exist here; it is stored so
    /// programs that propagate it - a parent passing it to children, say -
    /// behave coherently.
    pub(crate) fn exchange_error_mode(&self, mode: u32) -> u32 {
        let mut guard = self.error_mode.lock().expect("error mode");
        let previous = *guard;
        *guard = mode;
        previous
    }

    fn uptime_millis(&self) -> u64 {
        let ticks = self
            .clock
            .performance_count()
            .saturating_sub(self.clock_origin);
        ticks / (PERFORMANCE_FREQUENCY / 1_000)
    }

    /// The scheduling policy recorded for the synthetic process.
    pub fn priority_boost_disabled(&self) -> bool {
        self.priority_boost_disabled.load(Ordering::SeqCst)
    }

    /// The status the guest process exited with, once it has exited.
    pub fn exit_status(&self) -> Option<u32> {
        *self.exit_status.lock().expect("guest exit status")
    }

    /// Record one synthetic process write-barrier request and return the new
    /// generation. The sequential-consistency fence orders host-visible guest
    /// memory operations; no host processor is asked to flush a write queue.
    pub(crate) fn flush_process_write_buffers(&self) -> u64 {
        std::sync::atomic::fence(Ordering::SeqCst);
        self.process_barrier_epoch.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// How many guest handles are open across the kernel object, WinHTTP,
    /// socket, task queue, local user and save tables.
    pub fn open_handle_count(&self) -> usize {
        let objects = self
            .objects
            .lock()
            .expect("guest object state")
            .handles
            .len();
        let internet = self
            .winhttp
            .lock()
            .expect("WinHTTP handle table")
            .open_count();
        let sockets = self
            .winsock
            .lock()
            .expect("guest Winsock state")
            .open_count();
        let queues = self
            .gdk_queues
            .lock()
            .expect("GDK queue handle table")
            .open_count();
        let users = self
            .xusers
            .lock()
            .expect("XUser state")
            .active_runtime_resources();
        let saves = self
            .xgamesaves
            .lock()
            .expect("XGameSave state")
            .active_runtime_resources();
        objects + internet + sockets + queues + users + saves
    }

    /// A file on the synthetic `C:` drive, named as the guest names it.
    pub fn file_contents(&self, path: &str) -> Option<Vec<u8>> {
        let path = path.replace('/', "\\").to_ascii_lowercase();
        let name = path.strip_prefix("c:\\").unwrap_or(&path);
        self.objects
            .lock()
            .expect("guest object state")
            .drive_file_bytes(name)
    }

    /// Reserve the first status before entering guest shutdown callbacks.
    /// The boolean identifies the caller that first began shutdown.
    pub(crate) fn reserve_process_shutdown(&self, status: u32) -> (u32, bool) {
        let mut requested = self.shutdown_status.lock().expect("guest shutdown status");
        if let Some(first) = *requested {
            (first, false)
        } else {
            *requested = Some(status);
            (status, true)
        }
    }

    pub(crate) fn process_shutdown_started(&self) -> bool {
        self.shutdown_status
            .lock()
            .expect("guest shutdown status")
            .is_some()
    }

    /// End the guest process. The first exit decides the status; a later one
    /// reports it again and changes nothing.
    ///
    /// Every guest handle is closed: kernel objects, sockets and task queues.
    /// Files stay on the synthetic drive and the main image remains available
    /// to the host. Explicit Win32 process shutdown releases runtime images
    /// before reaching this point; direct CRT callers still bypass image
    /// release. This method does not run `atexit` functions.
    pub(crate) fn exit_process(&self, status: u32) -> u32 {
        let status = self.reserve_process_shutdown(status).0;
        let mut exited = self.exit_status.lock().expect("guest exit status");
        if let Some(first) = *exited {
            return first;
        }
        *exited = Some(status);
        // The three table locks are taken one at a time, never nested. A
        // spawned child shares the machine-wide table: its objects close
        // with the machine, not with the child - the pipe a sibling reads
        // survives this exit, as it does on Windows where handle tables are
        // per-process and the pipe object outlives one process's copies.
        if !self.shares_object_table {
            let mut objects = self.objects.lock().expect("guest object state");
            objects.handles.clear();
            objects.locks.clear();
        }
        self.winhttp
            .lock()
            .expect("WinHTTP handle table")
            .close_all();
        self.winsock
            .lock()
            .expect("guest Winsock state")
            .close_all();
        self.winsock_changed.notify_all();
        self.gdk_queues
            .lock()
            .expect("GDK queue handle table")
            .close_all();
        self.gdk_queue_changed.notify_all();
        self.xasync_ops
            .lock()
            .expect("XAsync operation table")
            .clear();
        status
    }

    /// Everything the guest has written to `stdout`, as the bytes a text-mode
    /// stream hands the operating system: each line feed the program wrote is
    /// a carriage return and a line feed here.
    pub fn standard_output(&self) -> Vec<u8> {
        self.crt_streams().output().to_vec()
    }

    /// Everything the guest has written to `stderr`, in the same form as
    /// [`Self::standard_output`].
    pub fn standard_error(&self) -> Vec<u8> {
        self.crt_streams().error().to_vec()
    }

    fn crt_streams(&self) -> std::sync::MutexGuard<'_, crt_streams::StandardStreams> {
        self.crt_streams.lock().expect("standard streams")
    }

    /// The process-local synthetic registry. Fresh sessions and spawned children start empty.
    pub(crate) fn guest_registry(&self) -> &Mutex<registry::GuestRegistry> {
        &self.guest_registry
    }

    fn console(&self) -> std::sync::MutexGuard<'_, ConsoleState> {
        self.console.lock().expect("console state")
    }

    /// The current standard input handle exactly as `GetStdHandle` answers
    /// it, after any `SetStdHandle` replacement.
    pub(crate) fn standard_input_handle(&self) -> u64 {
        let mut console = self.console();
        console.initialize();
        console.input_handle.expect("initialized input handle")
    }

    /// Bytes read from the captured standard input for the Win32 handle
    /// layer; empty once the finite captured input is consumed.
    pub(crate) fn read_standard_input(&self, count: usize) -> Vec<u8> {
        self.crt_streams().stdin_bytes(count)
    }

    fn com(&self) -> std::sync::MutexGuard<'_, com::Com> {
        self.com.lock().expect("COM state")
    }

    /// The shard holding `teb`'s last-error value. One TEB always maps to
    /// the same shard, so every operation on that thread's value is atomic
    /// under that shard's lock.
    fn last_error_shard(&self, teb: u64) -> &LastErrorShard {
        &self.last_errors[LastErrorShard::of(teb)]
    }

    /// Read the last-error value for a guest thread's TEB.
    pub fn last_error(&self, teb: u64) -> u32 {
        self.last_error_shard(teb)
            .errors
            .lock()
            .expect("guest last-error state")
            .get(&teb)
            .copied()
            .unwrap_or(0)
    }

    /// Forget the last-error value of a guest thread that has ended, so a
    /// later thread given the same TEB address starts at zero. Returns
    /// whether a nonzero value was dropped.
    ///
    /// Each service call names its own TEB and the values are sharded by TEB
    /// behind independent locks, so calls for different threads may run
    /// concurrently. Retire a TEB only once no service call for that thread
    /// is still running.
    pub fn retire_thread_last_error(&self, teb: u64) -> bool {
        self.last_error_shard(teb)
            .errors
            .lock()
            .expect("guest last-error state")
            .remove(&teb)
            .is_some()
    }

    pub(crate) fn set_last_error(&self, teb: u64, error: u32) {
        let mut errors = self
            .last_error_shard(teb)
            .errors
            .lock()
            .expect("guest last-error state");
        if error == 0 {
            errors.remove(&teb);
        } else {
            errors.insert(teb, error);
        }
    }

    fn crt_startup(&self) -> std::sync::MutexGuard<'_, crt_startup::CrtStartup> {
        self.crt_startup.lock().expect("C runtime startup state")
    }

    /// The application type the guest passed to `_set_app_type`, zero until it
    /// does. Nothing in the runtime depends on it.
    pub fn crt_app_type(&self) -> i32 {
        self.crt_startup().app_type()
    }

    /// The guest function passed to `__setusermatherr`, zero until one is. It
    /// is never called.
    pub fn crt_user_math_error(&self) -> u64 {
        self.crt_startup().user_math_error()
    }

    /// The value of an environment variable, resolved case-insensitively.
    pub fn environment_variable_value(&self, name: &str) -> Option<String> {
        self.environment
            .lock()
            .expect("guest environment")
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.clone())
    }

    /// Set or delete one environment variable, keeping the insertion order
    /// and the original casing of a first insertion.
    pub fn set_environment_variable(&self, name: &str, value: Option<&str>) {
        let mut environment = self.environment.lock().expect("guest environment");
        match value {
            Some(value) => {
                if let Some(entry) = environment
                    .iter_mut()
                    .find(|(key, _)| key.eq_ignore_ascii_case(name))
                {
                    entry.1 = value.to_owned();
                } else {
                    environment.push((name.to_owned(), value.to_owned()));
                }
            }
            None => environment.retain(|(key, _)| !key.eq_ignore_ascii_case(name)),
        }
    }

    /// The variables of the environment block, sorted upper-case first.
    pub fn environment_block_entries(&self) -> Vec<(String, String)> {
        let mut entries = self.environment.lock().expect("guest environment").clone();
        entries.sort_by_key(|entry| entry.0.to_uppercase());
        entries
    }

    /// Record a guest error and return the documented failure value.
    fn fail<T>(&self, teb: u64, error: u32, value: T) -> Result<T, ExitReason> {
        self.set_last_error(teb, error);
        Ok(value)
    }

    fn is_current_process(&self, teb: u64, handle: u64) -> bool {
        if handle == CURRENT_PROCESS {
            return true;
        }
        self.set_last_error(teb, ERROR_INVALID_HANDLE);
        false
    }
}

#[cfg(test)]
mod last_error_tests {
    use super::*;

    fn state() -> ServicesState {
        ServicesState::new(Arc::new(MockClock::new(0)))
    }

    #[test]
    fn last_error_round_trips_and_isolates_per_teb() {
        let state = state();
        const FIRST: u64 = 0x7ffd_0000;
        const SECOND: u64 = 0x7ffd_4000;
        assert_eq!(state.last_error(FIRST), 0);
        assert_eq!(state.last_error(SECOND), 0);

        state.set_last_error(FIRST, 1234);
        state.set_last_error(SECOND, 5678);
        assert_eq!(state.last_error(FIRST), 1234);
        assert_eq!(state.last_error(SECOND), 5678);

        // A different TEB hashing to the same shard must not alias the
        // first one's value.
        let same_shard = (1..100_000u64)
            .map(|i| FIRST + i * 0x1000)
            .find(|&teb| LastErrorShard::of(teb) == LastErrorShard::of(FIRST))
            .expect("another TEB in the first TEB's shard");
        assert_eq!(state.last_error(same_shard), 0);
        state.set_last_error(same_shard, 9);
        assert_eq!(state.last_error(FIRST), 1234);
        assert_eq!(state.last_error(same_shard), 9);

        // Zero clears the entry: a later thread reusing the TEB starts at
        // zero and retirement has nothing to drop.
        state.set_last_error(FIRST, 0);
        assert_eq!(state.last_error(FIRST), 0);
        assert!(!state.retire_thread_last_error(FIRST));

        // Retiring one TEB drops its value and leaves every other TEB alone.
        assert!(state.retire_thread_last_error(SECOND));
        assert!(!state.retire_thread_last_error(SECOND));
        assert_eq!(state.last_error(SECOND), 0);
        assert_eq!(state.last_error(same_shard), 9);
    }

    #[test]
    fn last_error_follows_the_teb_across_host_threads() {
        // The scheduler may run one guest thread's slices on different host
        // threads, so the value is keyed by TEB, not by host thread.
        let state = Arc::new(state());
        let teb = 0x5000;
        std::thread::spawn({
            let state = Arc::clone(&state);
            move || state.set_last_error(teb, 42)
        })
        .join()
        .unwrap();
        assert_eq!(state.last_error(teb), 42);
        assert!(state.retire_thread_last_error(teb));
    }
}

#[cfg(test)]
mod engagement_state_tests {
    use super::*;

    #[test]
    fn engagement_defaults_off_and_round_trips() {
        let state = ServicesState::new(Arc::new(MockClock::new(0)));
        assert!(!state.engagement());
        state.set_engagement(true);
        assert!(state.engagement());
        state.set_engagement(false);
        assert!(!state.engagement());
    }
}
