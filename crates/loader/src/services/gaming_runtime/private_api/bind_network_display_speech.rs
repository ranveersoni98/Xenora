impl PrivateRuntimeApi {
    /// Bind the networking class's 18 slots: preferred UDP port (sync and
    /// async pair), the offline security-information async trio (block
    /// completes `ERROR_NETWORK_UNREACHABLE`), certificate verification
    /// (unreachable), the fixed offline connectivity hint, and its
    /// register/unregister pair. Remaining slots are error stubs.
    fn bind_networking_slots(&self, registry: &mut ImportRegistry) -> Result<(), &'static str> {
        const NAMES: [&str; 15] = [
            "XNetworkingGetPreferredUdpPort",               // 3
            "XNetworkingGetPreferredUdpPortAsync",          // 4
            "XNetworkingGetPreferredUdpPortResult",         // 5
            "XNetworkingSlot6",                             // 6
            "XNetworkingSlot7",                             // 7
            "XNetworkingSecurityInformationAsync",          // 8
            "XNetworkingSecurityInformationResultSize",     // 9
            "XNetworkingSecurityInformationResult",         // 10
            "XNetworkingSlot11",                            // 11
            "XNetworkingSlot12",                            // 12
            "XNetworkingSlot13",                            // 13
            "XNetworkingVerifyCertificate",                 // 14
            "XNetworkingGetConnectivityHint",               // 15
            "XNetworkingRegisterConnectivityHintChanged",   // 16
            "XNetworkingUnregisterConnectivityHintChanged", // 17
        ];
        if registry.is_image_provider(NETWORKING_SLOTS) {
            return Err("interface slot ownership conflict");
        }
        for name in ["QueryInterface", "AddRef", "Release"]
            .into_iter()
            .chain(NAMES)
        {
            if registry.has_binding(NETWORKING_SLOTS, name) {
                return Err("interface slot ownership conflict");
            }
        }
        let mut vtable = Vec::with_capacity(NETWORKING_VTABLE_SLOTS);
        self.register_iunknown_slots(registry, NETWORKING_SLOTS, &mut vtable)?;
        let state_ref = || {
            self.inner
                .lock()
                .map_err(|_| "private runtime state poisoned")
                .map(|inner| inner.state.clone())
        };
        for name in NAMES {
            let shared = Arc::clone(&self.inner);
            match name {
                "XNetworkingGetPreferredUdpPort" => registry.register_with_status(
                    NETWORKING_SLOTS,
                    name,
                    ServiceStatus::Partial,
                    move |args, _, memory| net_udp_port(&shared, args, memory),
                ),
                "XNetworkingGetPreferredUdpPortAsync" => {
                    let state_ref = state_ref()?;
                    registry.register_with_status(
                        NETWORKING_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, memory| {
                            net_udp_port_async(&shared, &state_ref, args, memory)
                        },
                    );
                }
                "XNetworkingGetPreferredUdpPortResult" => {
                    let state_ref = state_ref()?;
                    registry.register_with_status(
                        NETWORKING_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, memory| {
                            net_udp_port_result(&shared, &state_ref, args, memory)
                        },
                    );
                }
                "XNetworkingSecurityInformationAsync" => {
                    let state_ref = state_ref()?;
                    registry.register_with_status(
                        NETWORKING_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, memory| {
                            net_security_async(&shared, &state_ref, args, memory)
                        },
                    );
                }
                "XNetworkingSecurityInformationResultSize" => {
                    let state_ref = state_ref()?;
                    registry.register_with_status(
                        NETWORKING_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, memory| net_security_size(&shared, &state_ref, args, memory),
                    );
                }
                "XNetworkingSecurityInformationResult" => {
                    let state_ref = state_ref()?;
                    registry.register_with_status(
                        NETWORKING_SLOTS,
                        name,
                        ServiceStatus::Partial,
                        move |args, _, _| Ok(net_security_result(&shared, &state_ref, args)),
                    );
                }
                "XNetworkingVerifyCertificate" => registry.register_with_status(
                    NETWORKING_SLOTS,
                    name,
                    ServiceStatus::Partial,
                    move |args, _, _| Ok(net_verify_certificate(&shared, args)),
                ),
                "XNetworkingGetConnectivityHint" => registry.register_with_status(
                    NETWORKING_SLOTS,
                    name,
                    ServiceStatus::Partial,
                    move |args, _, memory| net_connectivity_hint(&shared, args, memory),
                ),
                "XNetworkingRegisterConnectivityHintChanged" => registry.register_with_status(
                    NETWORKING_SLOTS,
                    name,
                    ServiceStatus::Partial,
                    move |args, _, memory| net_register_hint_changed(&shared, args, memory),
                ),
                "XNetworkingUnregisterConnectivityHintChanged" => registry.register_with_status(
                    NETWORKING_SLOTS,
                    name,
                    ServiceStatus::Partial,
                    move |args, _, _| Ok(net_unregister_hint_changed(&shared, args)),
                ),
                _ => registry.register_with_status(
                    NETWORKING_SLOTS,
                    name,
                    ServiceStatus::Stub,
                    move |args, _, _| Ok(not_implemented(&shared, args)),
                ),
            };
            vtable.push(expose(registry, NETWORKING_SLOTS, name)?);
        }
        let mut inner = self
            .inner
            .lock()
            .map_err(|_| "private runtime state poisoned")?;
        inner.networking.vtable = vtable;
        Ok(())
    }

    /// Bind the display HDR class's 5 slots: slot 4 answers SDR-disabled
    /// (2); slot 3 has no local model and stays an error stub.
    fn bind_display_slots(&self, registry: &mut ImportRegistry) -> Result<(), &'static str> {
        const NAMES: [&str; 2] = ["XDisplaySlot3", "XDisplayTryEnableHdr"];
        if registry.is_image_provider(DISPLAY_SLOTS) {
            return Err("interface slot ownership conflict");
        }
        for name in ["QueryInterface", "AddRef", "Release"]
            .into_iter()
            .chain(NAMES)
        {
            if registry.has_binding(DISPLAY_SLOTS, name) {
                return Err("interface slot ownership conflict");
            }
        }
        let mut vtable = Vec::with_capacity(DISPLAY_VTABLE_SLOTS);
        self.register_iunknown_slots(registry, DISPLAY_SLOTS, &mut vtable)?;
        for name in NAMES {
            let shared = Arc::clone(&self.inner);
            match name {
                "XDisplayTryEnableHdr" => registry.register_with_status(
                    DISPLAY_SLOTS,
                    name,
                    ServiceStatus::Partial,
                    move |args, _, _| Ok(display_try_enable_hdr(&shared, args)),
                ),
                _ => registry.register_with_status(
                    DISPLAY_SLOTS,
                    name,
                    ServiceStatus::Stub,
                    move |args, _, _| Ok(not_implemented(&shared, args)),
                ),
            };
            vtable.push(expose(registry, DISPLAY_SLOTS, name)?);
        }
        let mut inner = self
            .inner
            .lock()
            .map_err(|_| "private runtime state poisoned")?;
        inner.display.vtable = vtable;
        Ok(())
    }

    /// Bind the accessibility/speech class's 22 slots. No voice is installed
    /// in Xenora's model: enumeration answers `S_OK` and never invokes its
    /// callback, synthesizer/stream handles are opaque sentinels that every
    /// later call accepts and ignores, and streams report one silent 44-byte
    /// WAVE. Closed-captions/high-contrast/speech-to-text slots stay
    /// `E_NOTIMPL` stubs, as in the reference model.
    fn bind_speech_slots(&self, registry: &mut ImportRegistry) -> Result<(), &'static str> {
        const NAMES: [&str; 19] = [
            "XSpeechSlot3",
            "XSpeechSlot4",
            "XSpeechSlot5",
            "XSpeechSlot6",
            "XSpeechSlot7",
            "XSpeechEnumerateVoices",
            "XSpeechCreateSynthesizer",
            "XSpeechCloseSynthesizer",
            "XSpeechSetDefaultVoice",
            "XSpeechSetCustomVoice",
            "XSpeechCreateStream",
            "XSpeechCloseStream",
            "XSpeechGetStreamSize",
            "XSpeechGetStreamData",
            "XSpeechSlot17",
            "XSpeechSlot18",
            "XSpeechSlot19",
            "XSpeechSlot20",
            "XSpeechCreateStreamSsml",
        ];
        if registry.is_image_provider(SPEECH_SLOTS) {
            return Err("interface slot ownership conflict");
        }
        for name in ["QueryInterface", "AddRef", "Release"]
            .into_iter()
            .chain(NAMES)
        {
            if registry.has_binding(SPEECH_SLOTS, name) {
                return Err("interface slot ownership conflict");
            }
        }
        let mut vtable = Vec::with_capacity(SPEECH_VTABLE_SLOTS);
        self.register_iunknown_slots(registry, SPEECH_SLOTS, &mut vtable)?;
        for name in NAMES {
            let shared = Arc::clone(&self.inner);
            match name {
                "XSpeechEnumerateVoices" => registry.register_with_status(
                    SPEECH_SLOTS,
                    name,
                    ServiceStatus::Partial,
                    move |args, _, _| Ok(speech_enumerate_voices(&shared, args)),
                ),
                "XSpeechCreateSynthesizer" => registry.register_with_status(
                    SPEECH_SLOTS,
                    name,
                    ServiceStatus::Partial,
                    move |args, _, memory| {
                        speech_write_handle(&shared, args, memory, SPEECH_SYNTHESIZER, false)
                    },
                ),
                "XSpeechCreateStream" | "XSpeechCreateStreamSsml" => registry.register_with_status(
                    SPEECH_SLOTS,
                    name,
                    ServiceStatus::Partial,
                    move |args, _, memory| {
                        speech_write_handle(&shared, args, memory, SPEECH_STREAM, true)
                    },
                ),
                "XSpeechCloseSynthesizer"
                | "XSpeechCloseStream"
                | "XSpeechSetDefaultVoice"
                | "XSpeechSetCustomVoice" => registry.register_with_status(
                    SPEECH_SLOTS,
                    name,
                    ServiceStatus::Partial,
                    move |args, _, _| Ok(speech_accept(&shared, args)),
                ),
                "XSpeechGetStreamSize" => registry.register_with_status(
                    SPEECH_SLOTS,
                    name,
                    ServiceStatus::Partial,
                    move |args, _, memory| speech_stream_size(&shared, args, memory),
                ),
                "XSpeechGetStreamData" => registry.register_with_status(
                    SPEECH_SLOTS,
                    name,
                    ServiceStatus::Partial,
                    move |args, _, memory| speech_stream_data(&shared, args, memory),
                ),
                _ => registry.register_with_status(
                    SPEECH_SLOTS,
                    name,
                    ServiceStatus::Stub,
                    move |args, _, _| Ok(not_implemented(&shared, args)),
                ),
            };
            vtable.push(expose(registry, SPEECH_SLOTS, name)?);
        }
        let mut inner = self
            .inner
            .lock()
            .map_err(|_| "private runtime state poisoned")?;
        inner.speech.vtable = vtable;
        Ok(())
    }
}
