#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct InitRequest {
    generation: u8,
    // Keep both halves: mode 2 carries additional version words.
    gdk: u64,
    services: u64,
    mode: Option<u8>,
    options: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct ErrorRecord {
    status: u32,
    message: Vec<u8>,
}

#[derive(Default)]
struct VtableState {
    vtable: Vec<u64>,
    address: Option<u64>,
}

/// The interface classes `QueryApiImpl` serves in this module.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum InterfaceClass {
    Threading,
    User,
    Storage,
    Package,
    Networking,
    Display,
    Speech,
    System,
    Analytics,
    GameUi,
    GameSave,
    Store,
    GameTitle,
    GameFeatures,
    GameInvites,
    GameEvents,
    DisplayShell,
    DisplayCapture,
    UserGamertag,
    UserDevice,
}

#[derive(Default)]
struct Inner {
    refs: u32,
    request: Option<InitRequest>,
    objects: BTreeSet<u64>,
    user_objects: BTreeSet<u64>,
    storage_objects: BTreeSet<u64>,
    package_objects: BTreeSet<u64>,
    networking_objects: BTreeSet<u64>,
    display_objects: BTreeSet<u64>,
    speech_objects: BTreeSet<u64>,
    system_objects: BTreeSet<u64>,
    analytics_objects: BTreeSet<u64>,
    gameui_objects: BTreeSet<u64>,
    gamesave_objects: BTreeSet<u64>,
    store_objects: BTreeSet<u64>,
    game_title_objects: BTreeSet<u64>,
    game_features_objects: BTreeSet<u64>,
    game_invites_objects: BTreeSet<u64>,
    game_events_objects: BTreeSet<u64>,
    display_shell_objects: BTreeSet<u64>,
    display_capture_objects: BTreeSet<u64>,
    user_gamertag_objects: BTreeSet<u64>,
    user_device_objects: BTreeSet<u64>,
    heap: Option<u64>,
    next_serial: u32,
    threading: VtableState,
    user: VtableState,
    storage: VtableState,
    package: VtableState,
    networking: VtableState,
    display: VtableState,
    speech: VtableState,
    system: VtableState,
    analytics: VtableState,
    gameui: VtableState,
    gamesave: VtableState,
    store: VtableState,
    game_title: VtableState,
    game_features: VtableState,
    game_invites: VtableState,
    game_events: VtableState,
    display_shell: VtableState,
    display_capture: VtableState,
    user_gamertag: VtableState,
    user_device: VtableState,
    reports: VecDeque<ErrorRecord>,
    // Weak so an async slot helper can reach the live services state
    // without a strong cycle back into this provider.
    state: std::sync::Weak<ServicesState>,
    next_token: u64,
    /// Outcome of each completed player-picker async, keyed by its block:
    /// `Some(xuid)` is the one synthetic selection, `None` means nothing
    /// was selected. Written at slot 11 before the block completes and
    /// read by slots 12/13, so all three answer for the same request.
    /// Bounded by `PICKER_MAX_RESULTS`; one entry is evicted at the bound.
    picker_results: BTreeMap<u64, Option<u64>>,
    /// Occurrence counts per distinct rejected initialization argument set,
    /// so the rejection trace can be sampled instead of repeating on every
    /// retry. See `init_rejection_sampled`.
    init_rejections: BTreeMap<InitRejectionKey, u64>,
    /// Occurrence counts per distinct rejected `QueryApiImpl` probe
    /// `(class, iid, outcome tag)`, so the probe trace is sampled once per
    /// exact pair instead of repeating on every retry.
    query_probes: BTreeMap<([u8; 16], [u8; 16], u8), u64>,
}

/// Identity of one rejected initialization attempt for trace sampling:
/// `(generation, gdk, services, flags, options pointer, hresult, options
/// words)`. The options words are the readable payload projection, so a
/// different payload behind the same pointer is a different rejection.
type InitRejectionKey = (
    u8,
    u64,
    u64,
    u64,
    u64,
    u64,
    Option<u32>,
    Option<u32>,
    Option<u64>,
);

impl Inner {
    fn heap(&mut self, memory: &mut GuestMemory) -> Option<u64> {
        if let Some(heap) = self.heap.filter(|heap| memory.has_heap(*heap)) {
            return Some(heap);
        }
        let heap = memory.create_private_heap(0)?;
        self.heap = Some(heap);
        Some(heap)
    }

    /// Count one rejected initialization attempt and return its occurrence
    /// number for this exact argument set (1 for the first).
    fn record_init_rejection(&mut self, key: InitRejectionKey) -> u64 {
        let occurrence = self.init_rejections.entry(key).or_insert(0);
        *occurrence += 1;
        *occurrence
    }

    /// Count one rejected `QueryApiImpl` probe and return its occurrence
    /// number for this exact `(class, iid, outcome tag)` (1 for the first).
    fn record_query_probe(&mut self, class: [u8; 16], iid: [u8; 16], outcome: u8) -> u64 {
        let occurrence = self.query_probes.entry((class, iid, outcome)).or_insert(0);
        *occurrence += 1;
        *occurrence
    }

    /// Allocate one interface object of the requested class. `None` means the
    /// object table is full or that class's vtable has not been bound yet;
    /// the caller answers with a refusal.
    fn allocate(
        &mut self,
        memory: &mut GuestMemory,
        class: InterfaceClass,
    ) -> Result<Option<u64>, ExitReason> {
        let live = match class {
            InterfaceClass::Threading => self.objects.len(),
            InterfaceClass::User => self.user_objects.len(),
            InterfaceClass::Storage => self.storage_objects.len(),
            InterfaceClass::Package => self.package_objects.len(),
            InterfaceClass::Networking => self.networking_objects.len(),
            InterfaceClass::Display => self.display_objects.len(),
            InterfaceClass::Speech => self.speech_objects.len(),
            InterfaceClass::System => self.system_objects.len(),
            InterfaceClass::Analytics => self.analytics_objects.len(),
            InterfaceClass::GameUi => self.gameui_objects.len(),
            InterfaceClass::GameSave => self.gamesave_objects.len(),
            InterfaceClass::Store => self.store_objects.len(),
            InterfaceClass::GameTitle => self.game_title_objects.len(),
            InterfaceClass::GameFeatures => self.game_features_objects.len(),
            InterfaceClass::GameInvites => self.game_invites_objects.len(),
            InterfaceClass::GameEvents => self.game_events_objects.len(),
            InterfaceClass::DisplayShell => self.display_shell_objects.len(),
            InterfaceClass::DisplayCapture => self.display_capture_objects.len(),
            InterfaceClass::UserGamertag => self.user_gamertag_objects.len(),
            InterfaceClass::UserDevice => self.user_device_objects.len(),
        };
        let bound = match class {
            InterfaceClass::Threading => self.threading.vtable.len() == THREADING_VTABLE_SLOTS,
            InterfaceClass::User => self.user.vtable.len() == USER_VTABLE_SLOTS,
            InterfaceClass::Storage => self.storage.vtable.len() == STORAGE_VTABLE_SLOTS,
            InterfaceClass::Package => self.package.vtable.len() == PACKAGE_VTABLE_SLOTS,
            InterfaceClass::Networking => self.networking.vtable.len() == NETWORKING_VTABLE_SLOTS,
            InterfaceClass::Display => self.display.vtable.len() == DISPLAY_VTABLE_SLOTS,
            InterfaceClass::Speech => self.speech.vtable.len() == SPEECH_VTABLE_SLOTS,
            InterfaceClass::System => self.system.vtable.len() == SYSTEM_VTABLE_SLOTS,
            InterfaceClass::Analytics => self.analytics.vtable.len() == ANALYTICS_VTABLE_SLOTS,
            InterfaceClass::GameUi => self.gameui.vtable.len() == GAMEUI_VTABLE_SLOTS,
            InterfaceClass::GameSave => self.gamesave.vtable.len() == GAMESAVE_VTABLE_SLOTS,
            InterfaceClass::Store => self.store.vtable.len() == STORE_VTABLE_SLOTS,
            InterfaceClass::GameTitle => self.game_title.vtable.len() == GAME_TITLE_VTABLE_SLOTS,
            InterfaceClass::GameFeatures => {
                self.game_features.vtable.len() == GAME_FEATURES_VTABLE_SLOTS
            }
            InterfaceClass::GameInvites => {
                self.game_invites.vtable.len() == GAME_INVITES_VTABLE_SLOTS
            }
            InterfaceClass::GameEvents => self.game_events.vtable.len() == GAME_EVENTS_VTABLE_SLOTS,
            InterfaceClass::DisplayShell => {
                self.display_shell.vtable.len() == DISPLAY_SHELL_VTABLE_SLOTS
            }
            InterfaceClass::DisplayCapture => {
                self.display_capture.vtable.len() == DISPLAY_CAPTURE_VTABLE_SLOTS
            }
            InterfaceClass::UserGamertag => {
                self.user_gamertag.vtable.len() == USER_GAMERTAG_VTABLE_SLOTS
            }
            InterfaceClass::UserDevice => self.user_device.vtable.len() == USER_DEVICE_VTABLE_SLOTS,
        };
        if live >= OBJECT_LIMIT || !bound {
            return Ok(None);
        }
        let Some(heap) = self.heap(memory) else {
            return Ok(None);
        };
        let state = match class {
            InterfaceClass::Threading => &mut self.threading,
            InterfaceClass::User => &mut self.user,
            InterfaceClass::Storage => &mut self.storage,
            InterfaceClass::Package => &mut self.package,
            InterfaceClass::Networking => &mut self.networking,
            InterfaceClass::Display => &mut self.display,
            InterfaceClass::Speech => &mut self.speech,
            InterfaceClass::System => &mut self.system,
            InterfaceClass::Analytics => &mut self.analytics,
            InterfaceClass::GameUi => &mut self.gameui,
            InterfaceClass::GameSave => &mut self.gamesave,
            InterfaceClass::Store => &mut self.store,
            InterfaceClass::GameTitle => &mut self.game_title,
            InterfaceClass::GameFeatures => &mut self.game_features,
            InterfaceClass::GameInvites => &mut self.game_invites,
            InterfaceClass::GameEvents => &mut self.game_events,
            InterfaceClass::DisplayShell => &mut self.display_shell,
            InterfaceClass::DisplayCapture => &mut self.display_capture,
            InterfaceClass::UserGamertag => &mut self.user_gamertag,
            InterfaceClass::UserDevice => &mut self.user_device,
        };
        if state.address.is_none() {
            let size = state.vtable.len() * 8;
            // A heap-map failure is a refusal (`None` above), not a guest
            // trap: the reference objects are static and never fail here.
            let Ok(address) = memory.map_heap_allocation(heap, size) else {
                return Ok(None);
            };
            let mut data = Vec::with_capacity(size);
            for method in &state.vtable {
                data.extend_from_slice(&method.to_le_bytes());
            }
            if let Err(error) = memory.write_bytes(address, &data) {
                memory.release_heap_allocation(heap, address);
                return Err(ExitReason::MemoryFault(error));
            }
            state.address = Some(address);
        }
        let Some(vtable) = state.address else {
            return Ok(None);
        };
        let Ok(address) = memory.map_heap_allocation(heap, OBJECT_HEADER) else {
            return Ok(None);
        };
        let mut data = vec![0_u8; OBJECT_HEADER];
        data[..8].copy_from_slice(&vtable.to_le_bytes());
        data[8..12].copy_from_slice(&1_u32.to_le_bytes());
        data[12..16].copy_from_slice(&self.next_serial.to_le_bytes());
        if let Err(error) = memory.write_bytes(address, &data) {
            memory.release_heap_allocation(heap, address);
            return Err(ExitReason::MemoryFault(error));
        }
        self.next_serial = self.next_serial.wrapping_add(1);
        match class {
            InterfaceClass::Threading => {
                self.objects.insert(address);
            }
            InterfaceClass::User => {
                self.user_objects.insert(address);
            }
            InterfaceClass::Storage => {
                self.storage_objects.insert(address);
            }
            InterfaceClass::Package => {
                self.package_objects.insert(address);
            }
            InterfaceClass::Networking => {
                self.networking_objects.insert(address);
            }
            InterfaceClass::Display => {
                self.display_objects.insert(address);
            }
            InterfaceClass::Speech => {
                self.speech_objects.insert(address);
            }
            InterfaceClass::System => {
                self.system_objects.insert(address);
            }
            InterfaceClass::Analytics => {
                self.analytics_objects.insert(address);
            }
            InterfaceClass::GameUi => {
                self.gameui_objects.insert(address);
            }
            InterfaceClass::GameSave => {
                self.gamesave_objects.insert(address);
            }
            InterfaceClass::Store => {
                self.store_objects.insert(address);
            }
            InterfaceClass::GameTitle => {
                self.game_title_objects.insert(address);
            }
            InterfaceClass::GameFeatures => {
                self.game_features_objects.insert(address);
            }
            InterfaceClass::GameInvites => {
                self.game_invites_objects.insert(address);
            }
            InterfaceClass::GameEvents => {
                self.game_events_objects.insert(address);
            }
            InterfaceClass::DisplayShell => {
                self.display_shell_objects.insert(address);
            }
            InterfaceClass::DisplayCapture => {
                self.display_capture_objects.insert(address);
            }
            InterfaceClass::UserGamertag => {
                self.user_gamertag_objects.insert(address);
            }
            InterfaceClass::UserDevice => {
                self.user_device_objects.insert(address);
            }
        }
        Ok(Some(address))
    }
}

