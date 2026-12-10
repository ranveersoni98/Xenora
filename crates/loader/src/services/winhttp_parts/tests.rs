#[cfg(test)]
mod tests {
    use super::*;
    use crate::cpu::{CpuState, ExitReason, Register};
    use crate::import_table::ImportName;
    use crate::imports::Win64Args;
    use crate::memory::MemoryPermissions;
    use crate::services::MockClock;

    fn write_wide(memory: &mut GuestMemory, address: u64, text: &str) {
        for (index, unit) in text.encode_utf16().chain([0]).enumerate() {
            memory.write_u16(address + 2 * index as u64, unit).unwrap();
        }
    }

    fn read_test_wide(memory: &GuestMemory, address: u64, byte_len: u32) -> String {
        let units = (0..byte_len / 2)
            .map(|index| memory.read_u16(address + 2 * u64::from(index)).unwrap())
            .collect::<Vec<_>>();
        String::from_utf16(&units).unwrap()
    }

    fn write_test_system_time(memory: &mut GuestMemory, address: u64, fields: [u16; 8]) {
        for (index, field) in fields.into_iter().enumerate() {
            memory.write_u16(address + 2 * index as u64, field).unwrap();
        }
    }

    fn read_test_system_time(memory: &GuestMemory, address: u64) -> [u16; 8] {
        let mut fields = [0; 8];
        for (index, field) in fields.iter_mut().enumerate() {
            *field = memory.read_u16(address + 2 * index as u64).unwrap();
        }
        fields
    }

    fn call_import(
        registry: &mut ImportRegistry,
        memory: &mut GuestMemory,
        symbol: &str,
        args: &[u64],
    ) -> u64 {
        const RSP: u64 = 0x7000;
        const RETURN: u64 = 0x1000;
        let trampoline = registry
            .bind_slot(MODULE, &ImportName::Name(symbol.to_owned()), 0x6f00, memory)
            .unwrap()
            .address();
        let mut cpu = CpuState::default();
        for (register, value) in [Register::Rcx, Register::Rdx, Register::R8, Register::R9]
            .into_iter()
            .zip(args.iter().copied())
        {
            cpu.set(register, value);
        }
        cpu.set(Register::Rsp, RSP);
        memory.write_u64(RSP, RETURN).unwrap();
        for (index, value) in args.iter().copied().enumerate().skip(4) {
            memory
                .write_u64(RSP + 0x28 + (index as u64 - 4) * 8, value)
                .unwrap();
        }
        registry.dispatch(trampoline, &mut cpu, memory).unwrap();
        assert_eq!(cpu.rip, RETURN);
        cpu.get(Register::Rax)
    }

    struct Fixture {
        registry: ImportRegistry,
        state: Arc<ServicesState>,
        memory: GuestMemory,
    }

    impl Fixture {
        fn new() -> Self {
            let mut registry = ImportRegistry::new();
            let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(
                134116992000000000,
            ))));
            register(&mut registry, &state);
            let mut memory = GuestMemory::new();
            memory
                .map_region(0x1000, 0x8000, MemoryPermissions::READ_WRITE)
                .unwrap();
            write_wide(&mut memory, 0x2000, "XenoraTest/1.0");
            write_wide(&mut memory, 0x2100, "example.test");
            write_wide(&mut memory, 0x2200, "GET");
            write_wide(&mut memory, 0x2300, "/fixture");
            write_wide(&mut memory, 0x2400, "HTTP/1.1");
            Self {
                registry,
                state,
                memory,
            }
        }

        fn call(&mut self, symbol: &str, args: &[u64]) -> u64 {
            call_import(&mut self.registry, &mut self.memory, symbol, args)
        }

        fn open_session(&mut self) -> u64 {
            self.call("WinHttpOpen", &[0x2000, 1, 0, 0, 0])
        }

        fn open_connection(&mut self) -> (u64, u64) {
            let session = self.open_session();
            let connection = self.call("WinHttpConnect", &[session, 0x2100, 80, 0]);
            (session, connection)
        }
    }

    #[test]
    fn session_connection_request_and_close_have_owner_lifetimes() {
        let mut fixture = Fixture::new();
        let (session, connection) = fixture.open_connection();
        assert_ne!(session, 0);
        assert_ne!(connection, 0);
        assert_ne!(session, connection);
        write_wide(&mut fixture.memory, 0x2500, "text/plain");
        fixture.memory.write_u64(0x2580, 0x2500).unwrap();
        fixture.memory.write_u64(0x2588, 0).unwrap();
        let request = fixture.call(
            "WinHttpOpenRequest",
            &[connection, 0x2200, 0x2300, 0x2400, 0, 0x2580, 0],
        );
        assert_ne!(request, 0);
        assert_eq!(fixture.state.open_handle_count(), 3);
        assert_eq!(fixture.call("WinHttpCloseHandle", &[request]), 1);
        assert_eq!(fixture.call("WinHttpCloseHandle", &[request]), 0);
        assert_eq!(fixture.state.last_error(0), ERROR_INVALID_HANDLE);
        assert_eq!(fixture.call("WinHttpCloseHandle", &[connection]), 1);
        assert_eq!(fixture.call("WinHttpCloseHandle", &[session]), 1);
        assert_eq!(fixture.state.open_handle_count(), 0);
    }

    #[test]
    fn defaults_and_secure_flag_are_retained_without_transport() {
        let mut fixture = Fixture::new();
        let (_session, connection) = fixture.open_connection();
        let request = fixture.call(
            "WinHttpOpenRequest",
            &[connection, 0, 0, 0, 0, 0, WINHTTP_FLAG_SECURE as u64],
        );
        assert_ne!(request, 0);
        let handles = fixture.state.winhttp.lock().unwrap();
        assert!(matches!(
            handles.kind(request),
            Some(HandleKind::Request {
                verb,
                object_name,
                version,
                secure: true,
                ..
            }) if verb == "GET" && object_name.is_empty() && version == "HTTP/1.1"
        ));
    }

    #[test]
    fn invalid_parents_flags_strings_and_reserved_values_fail_honestly() {
        let mut fixture = Fixture::new();
        assert_eq!(fixture.call("WinHttpConnect", &[1234, 0x2100, 80, 0]), 0);
        assert_eq!(fixture.state.last_error(0), ERROR_INVALID_HANDLE);
        let wrong_parent = fixture.open_session();
        assert_eq!(
            fixture.call("WinHttpOpenRequest", &[wrong_parent, 0, 0, 0, 0, 0, 0]),
            0
        );
        assert_eq!(
            fixture.state.last_error(0),
            ERROR_WINHTTP_INCORRECT_HANDLE_TYPE
        );
        assert_eq!(fixture.call("WinHttpCloseHandle", &[wrong_parent]), 1);
        assert_eq!(fixture.call("WinHttpOpen", &[0x2000, 4, 0, 0, 0]), 0);
        assert_eq!(fixture.state.last_error(0), ERROR_NOT_SUPPORTED);
        assert_eq!(
            fixture.call("WinHttpOpen", &[0x2000, 1, 0, 0, WINHTTP_FLAG_ASYNC as u64]),
            0
        );
        assert_eq!(fixture.state.last_error(0), ERROR_NOT_SUPPORTED);
        let (_session, connection) = fixture.open_connection();
        assert_eq!(
            fixture.call(
                "WinHttpOpenRequest",
                &[connection, 0x2200, 0x2300, 0x2400, 0, 0, 4]
            ),
            0
        );
        assert_eq!(fixture.state.last_error(0), ERROR_NOT_SUPPORTED);
        fixture.memory.write_u16(0x2100, 0).unwrap();
        assert_eq!(fixture.call("WinHttpConnect", &[1234, 0x2100, 80, 0]), 0);
        assert_eq!(fixture.state.last_error(0), ERROR_WINHTTP_INVALID_URL);
    }

    #[test]
    fn process_exit_closes_the_winhttp_handle_table() {
        let mut fixture = Fixture::new();
        let (_session, connection) = fixture.open_connection();
        assert_ne!(connection, 0);
        assert_eq!(fixture.state.open_handle_count(), 2);
        assert_eq!(fixture.state.exit_process(7), 7);
        assert_eq!(fixture.state.open_handle_count(), 0);
    }

    #[test]
    fn internet_port_uses_only_the_low_sixteen_bits() {
        let mut fixture = Fixture::new();
        let session = fixture.open_session();
        let connection = fixture.call("WinHttpConnect", &[session, 0x2100, 0x1_0000_0050, 0]);
        assert_ne!(connection, 0);
        let handles = fixture.state.winhttp.lock().unwrap();
        assert!(matches!(
            handles.kind(connection),
            Some(HandleKind::Connection { port: 80, .. })
        ));
    }

    #[test]
    fn accept_types_are_copied_out_of_guest_memory() {
        let mut fixture = Fixture::new();
        write_wide(&mut fixture.memory, 0x2500, "text/plain");
        fixture.memory.write_u64(0x2600, 0x2500).unwrap();
        fixture.memory.write_u64(0x2608, 0).unwrap();
        let (_session, connection) = fixture.open_connection();
        let request = fixture.call("WinHttpOpenRequest", &[connection, 0, 0, 0, 0, 0x2600, 0]);
        assert_ne!(request, 0);
        write_wide(&mut fixture.memory, 0x2500, "text/html");
        let handles = fixture.state.winhttp.lock().unwrap();
        let Some(HandleKind::Request { transport, .. }) = handles.kind(request) else {
            panic!("request handle missing");
        };
        let transport = transport.lock().unwrap();
        assert!(
            transport
                .request_headers
                .iter()
                .any(|(name, value)| { name == "Accept" && value == "text/plain" })
        );
    }

    #[test]
    fn closing_a_parent_invalidates_operations_and_retains_the_request_snapshot() {
        let mut fixture = Fixture::new();
        let (session, connection) = fixture.open_connection();
        let request = fixture.call("WinHttpOpenRequest", &[connection, 0, 0, 0, 0, 0, 0]);
        assert_ne!(request, 0);
        assert_eq!(fixture.call("WinHttpCloseHandle", &[connection]), 1);
        assert_eq!(fixture.call("WinHttpCloseHandle", &[session]), 1);
        let handles = fixture.state.winhttp.lock().unwrap();
        assert!(handles.kind(request).is_none());
        assert!(matches!(
            handles.handles.get(&request).map(|entry| &entry.kind),
            Some(HandleKind::Request {
                server,
                port: 80,
                ..
            }) if server == "example.test"
        ));
    }

    #[test]
    fn timeout_defaults_and_request_inheritance_are_explicit() {
        let mut fixture = Fixture::new();
        let session = fixture.open_session();
        assert_ne!(session, 0);
        {
            let handles = fixture.state.winhttp.lock().unwrap();
            let Some(HandleKind::Session { timeouts, .. }) = handles.kind(session) else {
                panic!("session handle missing");
            };
            assert_eq!(*timeouts.lock().unwrap(), TimeoutSettings::default());
        }

        assert_eq!(
            fixture.call("WinHttpSetTimeouts", &[session, 0, 1_111, 2_222, 3_333]),
            1
        );
        let connection = fixture.call("WinHttpConnect", &[session, 0x2100, 80, 0]);
        assert_ne!(connection, 0);
        assert_eq!(
            fixture.call("WinHttpSetTimeouts", &[session, 0, 4_444, 5_555, 6_666]),
            1
        );
        let request = fixture.call("WinHttpOpenRequest", &[connection, 0, 0, 0, 0, 0, 0]);
        assert_ne!(request, 0);
        assert_eq!(
            fixture.call("WinHttpSetTimeouts", &[session, 0, 7_777, 8_888, 9_999]),
            1
        );
        {
            let handles = fixture.state.winhttp.lock().unwrap();
            let Some(HandleKind::Request { timeouts, .. }) = handles.kind(request) else {
                panic!("request handle missing");
            };
            assert_eq!(
                *timeouts.lock().unwrap(),
                TimeoutSettings {
                    resolve: 0,
                    connect: 4_444,
                    send: 5_555,
                    receive: 6_666,
                }
            );
        }

        assert_eq!(
            fixture.call(
                "WinHttpSetTimeouts",
                &[request, u64::from(u32::MAX), 1, 2, 3]
            ),
            1
        );
        let handles = fixture.state.winhttp.lock().unwrap();
        let Some(HandleKind::Request { timeouts, .. }) = handles.kind(request) else {
            panic!("request handle missing");
        };
        assert_eq!(
            *timeouts.lock().unwrap(),
            TimeoutSettings {
                resolve: u32::MAX,
                connect: 1,
                send: 2,
                receive: 3,
            }
        );
    }

    #[test]
    fn timeout_options_can_be_queried_from_sessions_and_requests() {
        let mut fixture = Fixture::new();
        let session = fixture.open_session();
        fixture.memory.write_u32(0x2900, 4).unwrap();
        assert_eq!(
            fixture.call("WinHttpQueryOption", &[session, 3, 0x2910, 0x2900]),
            1
        );
        assert_eq!(fixture.memory.read_u32(0x2900).unwrap(), 4);
        assert_eq!(fixture.memory.read_u32(0x2910).unwrap(), 60_000);

        assert_eq!(
            fixture.call("WinHttpSetTimeouts", &[session, 0, 1_111, 2_222, 3_333]),
            1
        );
        let connection = fixture.call("WinHttpConnect", &[session, 0x2100, 80, 0]);
        assert_eq!(
            fixture.call("WinHttpSetTimeouts", &[session, 0, 4_444, 5_555, 6_666]),
            1
        );
        let request = fixture.call("WinHttpOpenRequest", &[connection, 0, 0, 0, 0, 0, 0]);
        assert_ne!(request, 0);
        for (option, expected) in [(2, 0), (3, 4_444), (5, 5_555), (6, 6_666)] {
            fixture.memory.write_u32(0x2900, 4).unwrap();
            assert_eq!(
                fixture.call("WinHttpQueryOption", &[request, option, 0x2910, 0x2900]),
                1
            );
            assert_eq!(fixture.memory.read_u32(0x2910).unwrap(), expected);
        }
        assert_eq!(
            fixture.call(
                "WinHttpSetTimeouts",
                &[request, u64::from(u32::MAX), 1, 2, 3]
            ),
            1
        );
        fixture.memory.write_u32(0x2900, 4).unwrap();
        assert_eq!(
            fixture.call("WinHttpQueryOption", &[request, 2, 0x2910, 0x2900]),
            1
        );
        assert_eq!(fixture.memory.read_u32(0x2910).unwrap(), u32::MAX);
    }

    #[test]
    fn setting_timeout_options_preserves_dwords_and_request_inheritance() {
        let mut fixture = Fixture::new();
        let (session, connection) = fixture.open_connection();
        for (option, value) in [(2, u32::MAX), (3, 0x8000_0001), (5, 700), (6, 10_000)] {
            fixture.memory.write_u32(0x2910, value).unwrap();
            assert_eq!(
                fixture.call("WinHttpSetOption", &[session, option, 0x2910, 4]),
                1
            );
        }
        let request = fixture.call("WinHttpOpenRequest", &[connection, 0, 0, 0, 0, 0, 0]);
        assert_ne!(request, 0);

        fixture.memory.write_u32(0x2910, 240).unwrap();
        assert_eq!(
            fixture.call("WinHttpSetOption", &[request, 6, 0x2910, 4]),
            1
        );
        for (handle, option, expected) in [
            (request, 2, u32::MAX),
            (request, 3, 0x8000_0001),
            (request, 5, 700),
            (request, 6, 240),
            (session, 6, 10_000),
        ] {
            fixture.memory.write_u32(0x2900, 4).unwrap();
            assert_eq!(
                fixture.call("WinHttpQueryOption", &[handle, option, 0x2920, 0x2900]),
                1
            );
            assert_eq!(fixture.memory.read_u32(0x2920).unwrap(), expected);
        }
    }

    /// WINHTTP_OPTION_CONTEXT_VALUE is the caller's own opaque per-handle
    /// value: zero until set, an eight-byte DWORD_PTR on this bitness, and
    /// gone with the handle (Microsoft Learn, "Option Flags").
    #[test]
    fn context_value_round_trips_per_handle_and_dies_with_it() {
        let mut fixture = Fixture::new();
        let (session, connection) = fixture.open_connection();
        assert_ne!(connection, 0);
        // Unset reads as zero.
        fixture.memory.write_u32(0x2900, 8).unwrap();
        assert_eq!(
            fixture.call("WinHttpQueryOption", &[session, 78, 0x2920, 0x2900]),
            1
        );
        assert_eq!(fixture.memory.read_u64(0x2920).unwrap(), 0);
        // Set then query returns the exact value, here on two handles that
        // do not share one context.
        fixture.memory.write_u64(0x2910, 0xDEAD_BEEF_CAFE).unwrap();
        assert_eq!(
            fixture.call("WinHttpSetOption", &[session, 78, 0x2910, 8]),
            1
        );
        fixture.memory.write_u32(0x2900, 8).unwrap();
        assert_eq!(
            fixture.call("WinHttpQueryOption", &[connection, 78, 0x2920, 0x2900]),
            1
        );
        assert_eq!(fixture.memory.read_u64(0x2920).unwrap(), 0);
        fixture.memory.write_u32(0x2900, 8).unwrap();
        assert_eq!(
            fixture.call("WinHttpQueryOption", &[session, 78, 0x2920, 0x2900]),
            1
        );
        assert_eq!(fixture.memory.read_u64(0x2920).unwrap(), 0xDEAD_BEEF_CAFE);
        // The size is part of the contract: four bytes is not the option.
        assert_eq!(
            fixture.call("WinHttpSetOption", &[session, 78, 0x2910, 4]),
            0
        );
        // Closing the handle ends its context: the same numeric handle is no
        // handle at all, exactly as its other state is gone.
        assert_eq!(fixture.call("WinHttpCloseHandle", &[session]), 1);
        fixture.memory.write_u32(0x2900, 8).unwrap();
        assert_eq!(
            fixture.call("WinHttpQueryOption", &[session, 78, 0x2920, 0x2900]),
            0
        );
    }

    #[test]
    fn invalid_timeout_options_leave_current_values_intact() {
        let mut fixture = Fixture::new();
        let (session, connection) = fixture.open_connection();
        fixture.memory.write_u32(0x2910, 901).unwrap();
        for (args, error) in [
            ([session, 3, 0, 4], ERROR_INVALID_PARAMETER),
            ([session, 3, 0x2910, 3], ERROR_INVALID_PARAMETER),
            ([session, 3, 0x2910, 8], ERROR_INVALID_PARAMETER),
            ([session, 3, 0x9000, 4], ERROR_INVALID_PARAMETER),
            ([session, 4, 0x2910, 4], ERROR_WINHTTP_INVALID_OPTION),
            (
                [connection, 3, 0x2910, 4],
                ERROR_WINHTTP_INCORRECT_HANDLE_TYPE,
            ),
            ([0, 3, 0x2910, 4], ERROR_INVALID_HANDLE),
        ] {
            assert_eq!(fixture.call("WinHttpSetOption", &args), 0);
            assert_eq!(fixture.state.last_error(0), error);
        }
        fixture.memory.write_u32(0x2900, 4).unwrap();
        assert_eq!(
            fixture.call("WinHttpQueryOption", &[session, 3, 0x2920, 0x2900]),
            1
        );
        assert_eq!(fixture.memory.read_u32(0x2920).unwrap(), 60_000);
    }

    #[test]
    fn timeout_option_queries_report_required_size_and_bad_inputs() {
        let mut fixture = Fixture::new();
        let (session, connection) = fixture.open_connection();
        fixture.memory.write_u32(0x2900, 0).unwrap();
        assert_eq!(
            fixture.call("WinHttpQueryOption", &[session, 3, 0, 0x2900]),
            0
        );
        assert_eq!(fixture.state.last_error(0), ERROR_INSUFFICIENT_BUFFER);
        assert_eq!(fixture.memory.read_u32(0x2900).unwrap(), 4);
        fixture.memory.write_u32(0x2900, 3).unwrap();
        assert_eq!(
            fixture.call("WinHttpQueryOption", &[session, 3, 0x2910, 0x2900]),
            0
        );
        assert_eq!(fixture.state.last_error(0), ERROR_INSUFFICIENT_BUFFER);
        assert_eq!(fixture.memory.read_u32(0x2900).unwrap(), 4);

        assert_eq!(
            fixture.call("WinHttpQueryOption", &[session, 4, 0x2910, 0x2900]),
            0
        );
        assert_eq!(fixture.state.last_error(0), ERROR_WINHTTP_INVALID_OPTION);
        assert_eq!(
            fixture.call("WinHttpQueryOption", &[connection, 3, 0x2910, 0x2900]),
            0
        );
        assert_eq!(
            fixture.state.last_error(0),
            ERROR_WINHTTP_INCORRECT_HANDLE_TYPE
        );
        assert_eq!(
            fixture.call("WinHttpQueryOption", &[9999, 3, 0x2910, 0x2900]),
            0
        );
        assert_eq!(fixture.state.last_error(0), ERROR_INVALID_HANDLE);
        assert_eq!(
            fixture.call("WinHttpQueryOption", &[session, 3, 0x2910, 0]),
            0
        );
        assert_eq!(fixture.state.last_error(0), ERROR_INVALID_PARAMETER);
    }

    #[test]
    fn invalid_timeout_handles_and_values_fail_honestly() {
        let mut fixture = Fixture::new();
        let (session, connection) = fixture.open_connection();
        assert_eq!(
            fixture.call(
                "WinHttpSetTimeouts",
                &[session, u64::from(u32::MAX - 1), 1, 1, 1]
            ),
            0
        );
        assert_eq!(fixture.state.last_error(0), ERROR_INVALID_PARAMETER);
        assert_eq!(
            fixture.call("WinHttpSetTimeouts", &[connection, 0, 1, 1, 1]),
            0
        );
        assert_eq!(
            fixture.state.last_error(0),
            ERROR_WINHTTP_INCORRECT_HANDLE_TYPE
        );
        assert_eq!(fixture.call("WinHttpSetTimeouts", &[9999, 0, 1, 1, 1]), 0);
        assert_eq!(fixture.state.last_error(0), ERROR_INVALID_HANDLE);
    }

    #[test]
    fn receive_timeout_is_applied_to_a_silent_server() {
        use std::sync::mpsc;

        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let (stop_sender, stop_receiver) = mpsc::channel::<()>();
        let server = std::thread::spawn(move || {
            let (_stream, _) = listener.accept().unwrap();
            let _ = stop_receiver.recv_timeout(Duration::from_secs(5));
        });
        let mut fixture = Fixture::new();
        let request = open_loopback_request(&mut fixture, port);
        assert_eq!(
            fixture.call("WinHttpSetTimeouts", &[request, 5_000, 1_000, 1_000, 0]),
            1
        );
        fixture.memory.write_u32(0x2900, 50).unwrap();
        assert_eq!(
            fixture.call("WinHttpSetOption", &[request, 6, 0x2900, 4]),
            1
        );
        let context = 0xa9c4_4d01_cb53_6019;
        assert_eq!(
            fixture.call("WinHttpSendRequest", &[request, 0, 0, 0, 0, 0, context]),
            1
        );
        fixture.memory.write_u32(0x2920, 8).unwrap();
        assert_eq!(
            fixture.call(
                "WinHttpQueryOption",
                &[request, WINHTTP_OPTION_CONTEXT_VALUE as u64, 0x2930, 0x2920]
            ),
            1
        );
        assert_eq!(fixture.memory.read_u64(0x2930).unwrap(), context);
        assert_eq!(
            fixture.call("WinHttpSetTimeouts", &[request, 0, 1_000, 1_000, 50]),
            0
        );
        assert_eq!(
            fixture.state.last_error(0),
            ERROR_WINHTTP_INCORRECT_HANDLE_STATE
        );
        assert_eq!(
            fixture.call("WinHttpSetOption", &[request, 6, 0x2900, 4]),
            0
        );
        assert_eq!(
            fixture.state.last_error(0),
            ERROR_WINHTTP_INCORRECT_HANDLE_STATE
        );
        assert_eq!(fixture.call("WinHttpReceiveResponse", &[request, 0]), 0);
        assert_eq!(fixture.state.last_error(0), ERROR_WINHTTP_TIMEOUT);
        drop(stop_sender);
        server.join().unwrap();
    }

    type CapturedWires = Arc<Mutex<Vec<Vec<u8>>>>;
    type ChainServer = (CapturedWires, std::thread::JoinHandle<()>);

    /// Serves `responses` on sequential connections of one listener and
    /// captures the exact wire bytes of each request.
    fn serve_chain(
        responses: &'static [&'static [u8]],
    ) -> (u16, CapturedWires, std::thread::JoinHandle<()>) {
        use std::net::TcpListener;

        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let (captured, thread) = serve_chain_on(listener, responses);
        (port, captured, thread)
    }

    /// The connection-driving half of `serve_chain`, for tests that must know
    /// the port before formatting their responses.
    fn serve_chain_on(
        listener: std::net::TcpListener,
        responses: &'static [&'static [u8]],
    ) -> ChainServer {
        let captured = Arc::new(Mutex::new(Vec::new()));
        let captured_thread = Arc::clone(&captured);
        let thread = std::thread::spawn(move || {
            for response in responses {
                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut request = Vec::new();
                let mut buffer = [0; 1024];
                loop {
                    let count = stream.read(&mut buffer).unwrap();
                    if count == 0 {
                        break;
                    }
                    request.extend_from_slice(&buffer[..count]);
                    let complete = request
                        .windows(4)
                        .position(|window| window == b"\r\n\r\n")
                        .is_some_and(|header_end| {
                            let head = String::from_utf8_lossy(&request[..header_end]);
                            let body_length = head
                                .split("\r\n")
                                .find_map(|line| {
                                    let (name, value) = line.split_once(':')?;
                                    name.eq_ignore_ascii_case("content-length")
                                        .then(|| value.trim().parse::<usize>().ok())
                                        .flatten()
                                })
                                .unwrap_or(0);
                            request.len() >= header_end + 4 + body_length
                        });
                    if complete {
                        break;
                    }
                }
                captured_thread.lock().unwrap().push(request);
                stream.write_all(response).unwrap();
            }
        });
        (captured, thread)
    }

    fn serve_once(
        response: &'static [u8],
    ) -> (u16, Arc<Mutex<Vec<u8>>>, std::thread::JoinHandle<()>) {
        use std::net::TcpListener;

        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let captured = Arc::new(Mutex::new(Vec::new()));
        let captured_thread = Arc::clone(&captured);
        let thread = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut request = Vec::new();
            let mut buffer = [0; 1024];
            loop {
                let count = stream.read(&mut buffer).unwrap();
                if count == 0 {
                    break;
                }
                request.extend_from_slice(&buffer[..count]);
                let complete = request
                    .windows(4)
                    .position(|window| window == b"\r\n\r\n")
                    .is_some_and(|header_end| {
                        let head = String::from_utf8_lossy(&request[..header_end]);
                        let chunked = head.split("\r\n").any(|line| {
                            line.split_once(':').is_some_and(|(name, value)| {
                                name.trim().eq_ignore_ascii_case("transfer-encoding")
                                    && value.trim().eq_ignore_ascii_case("chunked")
                            })
                        });
                        if chunked {
                            return request[header_end + 4..]
                                .windows(5)
                                .any(|window| window == b"0\r\n\r\n");
                        }
                        let body_length = head
                            .split("\r\n")
                            .find_map(|line| {
                                let (name, value) = line.split_once(':')?;
                                name.eq_ignore_ascii_case("content-length")
                                    .then(|| value.trim().parse::<usize>().ok())
                                    .flatten()
                            })
                            .unwrap_or(0);
                        request.len() >= header_end + 4 + body_length
                    });
                if complete {
                    break;
                }
                assert!(request.len() < 16 * 1024);
            }
            *captured_thread.lock().unwrap() = request;
            stream.write_all(response).unwrap();
        });
        (port, captured, thread)
    }

    fn write_loopback_host(fixture: &mut Fixture) {
        write_wide(&mut fixture.memory, 0x2100, "127.0.0.1");
    }

    fn open_loopback_request(fixture: &mut Fixture, port: u16) -> u64 {
        write_loopback_host(fixture);
        let session = fixture.open_session();
        let connection = fixture.call("WinHttpConnect", &[session, 0x2100, port as u64, 0]);
        assert_ne!(connection, 0);
        write_wide(&mut fixture.memory, 0x2500, "text/plain");
        fixture.memory.write_u64(0x2580, 0x2500).unwrap();
        fixture.memory.write_u64(0x2588, 0).unwrap();
        let request = fixture.call(
            "WinHttpOpenRequest",
            &[connection, 0x2200, 0x2300, 0x2400, 0, 0x2580, 0],
        );
        assert_ne!(request, 0);
        request
    }

    #[test]
    fn loopback_address_mapping_never_requires_name_resolution() {
        let port = 12345;
        for name in ["localhost", "LOCALHOST", "LocalHost"] {
            assert_eq!(
                loopback_addresses(name, port).unwrap(),
                [
                    SocketAddr::from(([127, 0, 0, 1], port)),
                    SocketAddr::from((Ipv6Addr::LOCALHOST, port)),
                ]
            );
        }
        assert_eq!(
            loopback_addresses("127.42.1.2", port).unwrap(),
            [SocketAddr::from(([127, 42, 1, 2], port))]
        );
        for literal in ["::1", "[::1]", "0:0:0:0:0:0:0:1"] {
            assert_eq!(
                loopback_addresses(literal, port).unwrap(),
                [SocketAddr::from((Ipv6Addr::LOCALHOST, port))]
            );
        }
        for denied in [
            "example.invalid",
            "localhost.",
            "localhost.example.invalid",
            "127.1",
            "2130706433",
            "0.0.0.0",
            "192.0.2.1",
            "10.0.0.1",
            "169.254.1.1",
            "192.168.1.1",
            "::",
            "fc00::1",
            "fe80::1",
            "[2001:db8::1]",
            "::ffff:127.0.0.1",
            "::ffff:192.0.2.1",
            "[127.0.0.1]",
            "[::1",
            "::1]",
            "[::1]:80",
        ] {
            assert_eq!(
                loopback_addresses(denied, port),
                Err(ERROR_WINHTTP_CANNOT_CONNECT),
                "{denied}"
            );
        }
    }

    #[test]
    fn localhost_request_uses_the_deterministic_loopback_mapping() {
        let (port, captured, server) =
            serve_once(b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n");
        let mut fixture = Fixture::new();
        write_wide(&mut fixture.memory, 0x2100, "LoCaLhOsT");
        let session = fixture.open_session();
        let connection = fixture.call("WinHttpConnect", &[session, 0x2100, port as u64, 0]);
        assert_ne!(connection, 0);
        let request = fixture.call("WinHttpOpenRequest", &[connection, 0, 0, 0, 0, 0, 0]);
        assert_ne!(request, 0);
        assert_eq!(
            fixture.call("WinHttpSendRequest", &[request, 0, 0, 0, 0, 0, 0]),
            1
        );
        assert_eq!(fixture.call("WinHttpReceiveResponse", &[request, 0]), 1);
        server.join().unwrap();
        let wire = String::from_utf8(captured.lock().unwrap().clone()).unwrap();
        assert!(wire.contains(&format!("Host: LoCaLhOsT:{port}\r\n")));
    }

    #[test]
    fn ipv6_loopback_request_and_absolute_redirect_use_bracketed_authorities() {
        let listener = std::net::TcpListener::bind((Ipv6Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let first: &'static [u8] = Box::leak(
            format!(
                "HTTP/1.1 301 Moved\r\nContent-Length: 0\r\nLocation: http://[::1]:{port}/final\r\n\r\n"
            )
            .into_bytes()
            .into_boxed_slice(),
        );
        let responses: &'static [&'static [u8]] = Box::leak(Box::new([
            first,
            b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n" as &[u8],
        ]));
        let (captured, server) = serve_chain_on(listener, responses);
        let mut fixture = Fixture::new();
        write_wide(&mut fixture.memory, 0x2100, "::1");
        let session = fixture.open_session();
        let connection = fixture.call("WinHttpConnect", &[session, 0x2100, port as u64, 0]);
        assert_ne!(connection, 0);
        let request = fixture.call("WinHttpOpenRequest", &[connection, 0, 0, 0, 0, 0, 0]);
        assert_ne!(request, 0);
        assert_eq!(
            fixture.call("WinHttpSendRequest", &[request, 0, 0, 0, 0, 0, 0]),
            1
        );
        assert_eq!(fixture.call("WinHttpReceiveResponse", &[request, 0]), 1);
        server.join().unwrap();
        let wires = captured.lock().unwrap();
        assert_eq!(wires.len(), 2);
        assert!(wires[1].starts_with(b"GET /final HTTP/1.1\r\n"));
        for wire in wires.iter() {
            assert!(String::from_utf8_lossy(wire).contains(&format!("Host: [::1]:{port}\r\n")));
        }
    }

    #[test]
    fn external_targets_allow_offline_handles_but_fail_transport() {
        for host in ["example.invalid", "192.0.2.1", "[2001:db8::1]"] {
            let mut fixture = Fixture::new();
            write_wide(&mut fixture.memory, 0x2100, host);
            let (session, connection) = fixture.open_connection();
            assert_ne!(connection, 0);
            let request = fixture.call("WinHttpOpenRequest", &[connection, 0, 0, 0, 0, 0, 0]);
            assert_ne!(request, 0);
            assert_eq!(
                fixture.call("WinHttpSetTimeouts", &[request, 50, 50, 50, 50]),
                1
            );
            assert_eq!(
                fixture.call("WinHttpSendRequest", &[request, 0, 0, 0, 0, 0, 0]),
                0
            );
            assert_eq!(fixture.state.last_error(0), ERROR_WINHTTP_CANNOT_CONNECT);
            assert_eq!(fixture.call("WinHttpReceiveResponse", &[request, 0]), 0);
            assert_eq!(
                fixture.state.last_error(0),
                ERROR_WINHTTP_INCORRECT_HANDLE_STATE
            );
            assert_eq!(
                fixture.call("WinHttpSendRequest", &[request, 0, 0, 0, 0, 0, 0]),
                0
            );
            assert_eq!(
                fixture.state.last_error(0),
                ERROR_WINHTTP_INCORRECT_HANDLE_STATE
            );
            for handle in [request, connection, session] {
                assert_eq!(fixture.call("WinHttpCloseHandle", &[handle]), 1);
            }
        }
    }

    #[test]
    fn configured_headers_are_copied_merged_and_sent_on_the_wire() {
        let (port, captured, server) =
            serve_once(b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n");
        let mut fixture = Fixture::new();
        write_wide(&mut fixture.memory, 0x2200, "POST");
        let request = open_loopback_request(&mut fixture, port);

        let mut add = |text: &str, units, modifiers| {
            write_wide(&mut fixture.memory, 0x2700, text);
            fixture.call(
                "WinHttpAddRequestHeaders",
                &[request, 0x2700, units, modifiers],
            )
        };
        let initial = "X-Trace: one\r\nX-Drop: obsolete";
        assert_eq!(
            add(&format!("{initial}ignored"), initial.len() as u64, 0),
            1
        );
        assert_eq!(add("x-TRACE: two", u64::from(u32::MAX), 0x4000_0000), 1);
        assert_eq!(add("X-Drop:", u64::from(u32::MAX), 0x8000_0000), 1);
        assert_eq!(
            add("accept: application/json", u64::from(u32::MAX), 0x8000_0000),
            1
        );
        assert_eq!(
            add(
                "X-Omitted: first\r\nx-trace: duplicate",
                u64::from(u32::MAX),
                0x1000_0000
            ),
            0
        );
        assert_eq!(fixture.state.last_error(0), 12155);
        write_wide(&mut fixture.memory, 0x2700, "X-Once: transient\r\n");
        let body = [0, b'A', 0xff];
        fixture.memory.write_bytes(0x2800, &body).unwrap();
        assert_eq!(
            fixture.call(
                "WinHttpSendRequest",
                &[request, 0x2700, u64::from(u32::MAX), 0x2800, 3, 3, 0]
            ),
            1
        );
        assert_eq!(
            fixture.call(
                "WinHttpAddRequestHeaders",
                &[request, 0x2700, u64::from(u32::MAX), 0]
            ),
            0
        );
        assert_eq!(
            fixture.state.last_error(0),
            ERROR_WINHTTP_INCORRECT_HANDLE_STATE
        );
        assert_eq!(fixture.call("WinHttpReceiveResponse", &[request, 0]), 1);
        server.join().unwrap();
        let captured = captured.lock().unwrap();
        let mut expected = format!(
            "POST /fixture HTTP/1.1\r\n\
             Host: 127.0.0.1:{port}\r\n\
             User-Agent: XenoraTest/1.0\r\n\
             Accept: application/json\r\n\
             X-Trace: one, two\r\n\
             X-Once: transient\r\n\
             Content-Length: 3\r\n\
             Connection: close\r\n\r\n"
        )
        .into_bytes();
        expected.extend_from_slice(&body);
        assert_eq!(*captured, expected);
    }

    #[test]
    fn request_header_updates_reject_bad_pointers_handles_and_framing() {
        let mut fixture = Fixture::new();
        let (session, connection) = fixture.open_connection();
        let request = fixture.call("WinHttpOpenRequest", &[connection, 0, 0, 0, 0, 0, 0]);
        write_wide(&mut fixture.memory, 0x2700, "X-Test: okay");
        for (args, error) in [
            (
                [session, 0x2700, 12, 0],
                ERROR_WINHTTP_INCORRECT_HANDLE_TYPE,
            ),
            ([request, 0, 0, 0], ERROR_INVALID_PARAMETER),
            ([request, 0x9000, 5, 0], ERROR_INVALID_PARAMETER),
            ([request, 0x2700, 4097, 0], ERROR_INVALID_PARAMETER),
            ([request, 0x2700, 12, 1], ERROR_NOT_SUPPORTED),
            ([1, 0x2700, 12, 0], ERROR_INVALID_HANDLE),
        ] {
            assert_eq!(fixture.call("WinHttpAddRequestHeaders", &args), 0);
            assert_eq!(fixture.state.last_error(0), error);
        }
        for (text, error) in [
            ("bad name: data", ERROR_INVALID_PARAMETER),
            ("X-Okay: value\nX-Other: data", ERROR_INVALID_PARAMETER),
            ("hOsT: outside", ERROR_NOT_SUPPORTED),
            ("Transfer-Encoding: gzip", ERROR_NOT_SUPPORTED),
        ] {
            write_wide(&mut fixture.memory, 0x2700, text);
            assert_eq!(
                fixture.call(
                    "WinHttpAddRequestHeaders",
                    &[request, 0x2700, u64::from(u32::MAX), 0]
                ),
                0
            );
            assert_eq!(fixture.state.last_error(0), error);
        }
    }

    #[test]
    fn synchronous_plaintext_get_reads_status_and_response_body() {
        let (port, captured, server) = serve_once(
            b"HTTP/1.1 203 Non-Authoritative\r\nContent-Length: 11\r\nContent-Type: text/plain\r\nX-Server: fixture\r\n\r\nhello WORLD",
        );
        let mut fixture = Fixture::new();
        let request = open_loopback_request(&mut fixture, port);
        write_wide(&mut fixture.memory, 0x2700, "X-Fixture: yes\r\n");
        assert_eq!(
            fixture.call(
                "WinHttpSendRequest",
                &[request, 0x2700, u32::MAX as u64, 0, 0, 0, 0xabc]
            ),
            1
        );
        assert_eq!(fixture.call("WinHttpReceiveResponse", &[request, 0]), 1);
        fixture.memory.write_u32(0x2908, 2).unwrap();
        assert_eq!(
            fixture.call(
                "WinHttpQueryHeaders",
                &[
                    request,
                    (WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER) as u64,
                    0,
                    0x2900,
                    0x2908,
                    0,
                ]
            ),
            0
        );
        assert_eq!(fixture.state.last_error(0), ERROR_INSUFFICIENT_BUFFER);
        assert_eq!(fixture.memory.read_u32(0x2908).unwrap(), 4);
        fixture.memory.write_u32(0x2908, 4).unwrap();
        assert_eq!(
            fixture.call(
                "WinHttpQueryHeaders",
                &[
                    request,
                    (WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER) as u64,
                    0,
                    0x2900,
                    0x2908,
                    0,
                ]
            ),
            1
        );
        assert_eq!(fixture.memory.read_u32(0x2900).unwrap(), 203);

        fixture.memory.write_u32(0x2928, 256).unwrap();
        assert_eq!(
            fixture.call(
                "WinHttpQueryHeaders",
                &[
                    request,
                    WINHTTP_QUERY_STATUS_TEXT as u64,
                    0,
                    0x3000,
                    0x2928,
                    0
                ]
            ),
            1
        );
        assert_eq!(fixture.memory.read_u32(0x2928).unwrap(), 34);
        assert_eq!(
            read_test_wide(&fixture.memory, 0x3000, 34),
            "Non-Authoritative"
        );

        fixture.memory.write_u32(0x2938, 4).unwrap();
        assert_eq!(
            fixture.call(
                "WinHttpQueryHeaders",
                &[
                    request,
                    (WINHTTP_QUERY_CONTENT_LENGTH | WINHTTP_QUERY_FLAG_NUMBER) as u64,
                    0,
                    0x3020,
                    0x2938,
                    0,
                ]
            ),
            1
        );
        assert_eq!(fixture.memory.read_u32(0x3020).unwrap(), 11);

        fixture.memory.write_u32(0x2948, 256).unwrap();
        assert_eq!(
            fixture.call(
                "WinHttpQueryHeaders",
                &[
                    request,
                    WINHTTP_QUERY_CONTENT_TYPE as u64,
                    0,
                    0x3040,
                    0x2948,
                    0
                ]
            ),
            1
        );
        assert_eq!(fixture.memory.read_u32(0x2948).unwrap(), 20);
        assert_eq!(read_test_wide(&fixture.memory, 0x3040, 20), "text/plain");

        fixture.memory.write_u32(0x2958, 256).unwrap();
        assert_eq!(
            fixture.call(
                "WinHttpQueryHeaders",
                &[request, WINHTTP_QUERY_SERVER as u64, 0, 0x3080, 0x2958, 0]
            ),
            0
        );
        assert_eq!(fixture.state.last_error(0), ERROR_WINHTTP_HEADER_NOT_FOUND);
        assert_eq!(
            fixture.call("WinHttpQueryDataAvailable", &[request, 0x2910]),
            1
        );
        let available = fixture.memory.read_u32(0x2910).unwrap();
        assert!((1..=11).contains(&available));
        assert_eq!(
            fixture.call("WinHttpReadData", &[request, 0x2a00, 5, 0x2914]),
            1
        );
        assert_eq!(fixture.memory.read_u32(0x2914).unwrap(), 5);
        let mut first = [0; 5];
        fixture.memory.read_bytes(0x2a00, &mut first).unwrap();
        assert_eq!(&first, b"hello");
        assert_eq!(
            fixture.call("WinHttpReadData", &[request, 0x2a10, 64, 0x2914]),
            1
        );
        assert_eq!(fixture.memory.read_u32(0x2914).unwrap(), 6);
        let mut rest = [0; 6];
        fixture.memory.read_bytes(0x2a10, &mut rest).unwrap();
        assert_eq!(&rest, b" WORLD");
        assert_eq!(
            fixture.call("WinHttpReadData", &[request, 0x2a20, 8, 0x2914]),
            1
        );
        assert_eq!(fixture.memory.read_u32(0x2914).unwrap(), 0);
        server.join().unwrap();
        let wire = captured.lock().unwrap().clone();
        let wire = String::from_utf8(wire).unwrap();
        assert!(wire.starts_with("GET /fixture HTTP/1.1\r\n"));
        assert!(wire.contains(&format!("Host: 127.0.0.1:{port}\r\n")));
        assert!(wire.contains("User-Agent: XenoraTest/1.0\r\n"));
        assert!(wire.contains("Accept: text/plain\r\n"));
        assert!(wire.contains("X-Fixture: yes\r\n"));
        assert!(wire.contains("Connection: close\r\n\r\n"));
    }

    #[test]
    fn optional_request_data_is_copied_into_the_wire_body() {
        let (port, captured, server) =
            serve_once(b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n");
        let mut fixture = Fixture::new();
        write_wide(&mut fixture.memory, 0x2200, "POST");
        let request = open_loopback_request(&mut fixture, port);
        fixture.memory.write_bytes(0x2800, b"data").unwrap();
        assert_eq!(
            fixture.call("WinHttpSendRequest", &[request, 0, 0, 0x2800, 4, 4, 0]),
            1
        );
        assert_eq!(fixture.call("WinHttpReceiveResponse", &[request, 0]), 1);
        server.join().unwrap();
        let wire = captured.lock().unwrap().clone();
        let text = String::from_utf8_lossy(&wire);
        assert!(text.starts_with("POST /fixture HTTP/1.1\r\n"));
        assert!(text.contains("Content-Length: 4\r\n"));
        assert!(wire.ends_with(b"data"));
    }

    #[test]
    fn chunked_upload_writes_verbatim_and_receives_after_the_terminal_chunk() {
        let (port, captured, server) =
            serve_once(b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n");
        let mut fixture = Fixture::new();
        write_wide(&mut fixture.memory, 0x2200, "POST");
        let request = open_loopback_request(&mut fixture, port);
        write_wide(
            &mut fixture.memory,
            0x2700,
            "Transfer-Encoding: chunked\r\n",
        );
        assert_eq!(
            fixture.call(
                "WinHttpSendRequest",
                &[request, 0x2700, u32::MAX as u64, 0, 0, 0, 0]
            ),
            1
        );
        // The caller frames the chunks itself; the transport copies bytes verbatim.
        for chunk in [
            b"5\r\n" as &[u8],
            b"hello",
            b"\r\n6\r\n world",
            b"\r\n0\r\n\r\n",
        ] {
            fixture.memory.write_bytes(0x2800, chunk).unwrap();
            fixture.memory.write_u32(0x2904, 0).unwrap();
            assert_eq!(
                fixture.call(
                    "WinHttpWriteData",
                    &[request, 0x2800, chunk.len() as u64, 0x2904]
                ),
                1
            );
            assert_eq!(
                fixture.memory.read_u32(0x2904).unwrap() as usize,
                chunk.len()
            );
        }
        // No fixed-length accounting completes the upload; the terminal chunk
        // is caller data, so receiving is accepted from the writing phase.
        assert_eq!(fixture.call("WinHttpReceiveResponse", &[request, 0]), 1);
        server.join().unwrap();
        let wire = captured.lock().unwrap().clone();
        let text = String::from_utf8_lossy(&wire);
        assert!(text.starts_with("POST /fixture HTTP/1.1\r\n"));
        assert!(text.contains("Transfer-Encoding: chunked\r\n"));
        assert!(!text.contains("Content-Length"));
        assert!(wire.ends_with(b"5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n"));
    }

    #[test]
    fn chunked_upload_rejects_length_combinations_and_extra_writes() {
        let (port, _captured, server) =
            serve_once(b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n");
        let mut fixture = Fixture::new();
        write_wide(&mut fixture.memory, 0x2200, "POST");
        let request = open_loopback_request(&mut fixture, port);
        write_wide(
            &mut fixture.memory,
            0x2700,
            "Transfer-Encoding: chunked\r\n",
        );
        fixture.memory.write_bytes(0x2800, b"data").unwrap();
        // Optional data or a declared total length cannot combine with the
        // Transfer-Encoding header, as the WinHttpSendRequest reference states.
        for args in [
            [request, 0x2700, u32::MAX as u64, 0x2800, 4, 4, 0],
            [request, 0x2700, u32::MAX as u64, 0, 0, 8, 0],
        ] {
            assert_eq!(fixture.call("WinHttpSendRequest", &args), 0);
            assert_eq!(fixture.state.last_error(0), ERROR_INVALID_PARAMETER);
        }
        // A fixed-length request still completes and refuses further writes.
        write_wide(&mut fixture.memory, 0x2700, "X-Fixture: yes\r\n");
        assert_eq!(
            fixture.call(
                "WinHttpSendRequest",
                &[request, 0x2700, u32::MAX as u64, 0x2800, 4, 4, 0]
            ),
            1
        );
        assert_eq!(
            fixture.call("WinHttpWriteData", &[request, 0x2800, 1, 0x2904]),
            0
        );
        assert_eq!(
            fixture.state.last_error(0),
            ERROR_WINHTTP_INCORRECT_HANDLE_STATE
        );
        assert_eq!(fixture.call("WinHttpReceiveResponse", &[request, 0]), 1);
        server.join().unwrap();
    }

    #[test]
    fn raw_headers_crlf_returns_the_exact_wire_head_with_documented_sizing() {
        let (port, _captured, server) = serve_once(
            b"HTTP/1.1 203 Non-Authoritative\r\nContent-Length: 11\r\nContent-Type: text/plain\r\nX-Server: fixture\r\n\r\nhello WORLD",
        );
        let mut fixture = Fixture::new();
        let request = open_loopback_request(&mut fixture, port);
        assert_eq!(
            fixture.call("WinHttpSendRequest", &[request, 0, 0, 0, 0, 0, 0]),
            1
        );
        assert_eq!(fixture.call("WinHttpReceiveResponse", &[request, 0]), 1);
        let expected = "HTTP/1.1 203 Non-Authoritative\r\nContent-Length: 11\r\nContent-Type: text/plain\r\nX-Server: fixture\r\n";
        let units = expected.encode_utf16().count();
        let required = ((units + 1) * 2) as u32;
        // Sizing: absent or short buffers report the required byte count
        // including the terminator and write nothing.
        for (buffer, capacity) in [(0u64, 0u32), (0x2a00, required - 2)] {
            fixture.memory.write_u32(0x2908, capacity).unwrap();
            assert_eq!(
                fixture.call(
                    "WinHttpQueryHeaders",
                    &[
                        request,
                        WINHTTP_QUERY_RAW_HEADERS_CRLF as u64,
                        0,
                        buffer,
                        0x2908,
                        0
                    ]
                ),
                0
            );
            assert_eq!(fixture.state.last_error(0), ERROR_INSUFFICIENT_BUFFER);
            assert_eq!(fixture.memory.read_u32(0x2908).unwrap(), required);
        }
        // Exact capacity succeeds and reports the count excluding the terminator.
        fixture.memory.write_u32(0x2908, required).unwrap();
        assert_eq!(
            fixture.call(
                "WinHttpQueryHeaders",
                &[
                    request,
                    WINHTTP_QUERY_RAW_HEADERS_CRLF as u64,
                    0,
                    0x2a00,
                    0x2908,
                    0
                ]
            ),
            1
        );
        assert_eq!(fixture.memory.read_u32(0x2908).unwrap(), (units * 2) as u32);
        let mut bytes = vec![0u8; units * 2 + 2];
        fixture.memory.read_bytes(0x2a00, &mut bytes).unwrap();
        let (words, _) = bytes.as_chunks::<2>();
        let text = String::from_utf16(
            &words
                .iter()
                .copied()
                .map(u16::from_le_bytes)
                .collect::<Vec<_>>(),
        )
        .unwrap();
        assert_eq!(text, format!("{expected}\0"));
        server.join().unwrap();
    }

    #[test]
    fn duplicate_headers_enumerate_through_the_index_parameter() {
        let (port, _captured, server) = serve_once(
            b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nX-Dup: first\r\nX-Other: middle\r\nX-Dup: second\r\n\r\n",
        );
        let mut fixture = Fixture::new();
        let request = open_loopback_request(&mut fixture, port);
        assert_eq!(
            fixture.call("WinHttpSendRequest", &[request, 0, 0, 0, 0, 0, 0]),
            1
        );
        assert_eq!(fixture.call("WinHttpReceiveResponse", &[request, 0]), 1);
        write_wide(&mut fixture.memory, 0x2700, "x-dup");
        let query = |fixture: &mut Fixture, index: u32| {
            fixture.memory.write_u32(0x2910, index).unwrap();
            fixture.memory.write_u32(0x2908, 128).unwrap();
            let result = fixture.call(
                "WinHttpQueryHeaders",
                &[
                    request,
                    WINHTTP_QUERY_CUSTOM as u64,
                    0x2700,
                    0x2a00,
                    0x2908,
                    0x2910,
                ],
            );
            let mut bytes = [0u8; 64];
            fixture.memory.read_bytes(0x2a00, &mut bytes).unwrap();
            let text = String::from_utf16(
                &bytes
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .copied()
                    .map(u16::from_le_bytes)
                    .take_while(|unit| *unit != 0)
                    .collect::<Vec<_>>(),
            )
            .unwrap();
            (result, text, fixture.memory.read_u32(0x2910).unwrap())
        };
        // Index 0 answers the first occurrence and advances the index, so the
        // enumeration loop the public evidence shows walks the duplicates.
        assert_eq!(query(&mut fixture, 0), (1, "first".to_owned(), 1));
        assert_eq!(query(&mut fixture, 1), (1, "second".to_owned(), 2));
        // An index past the last occurrence is the same not-found error as a
        // missing header, and the index stays where it was.
        let (result, _, index) = query(&mut fixture, 2);
        assert_eq!((result, index), (0, 2));
        assert_eq!(fixture.state.last_error(0), ERROR_WINHTTP_HEADER_NOT_FOUND);
        server.join().unwrap();
    }

    #[test]
    fn raw_headers_nul_separated_form_transcribes_the_wire_text_with_textual_sizing() {
        let (port, _captured, server) = serve_once(
            b"HTTP/1.1 203 Non-Authoritative\r\nContent-Length: 11\r\nContent-Type: text/plain\r\nX-Server: fixture\r\n\r\n",
        );
        let mut fixture = Fixture::new();
        let request = open_loopback_request(&mut fixture, port);
        assert_eq!(
            fixture.call("WinHttpSendRequest", &[request, 0, 0, 0, 0, 0, 0]),
            1
        );
        assert_eq!(fixture.call("WinHttpReceiveResponse", &[request, 0]), 1);
        // The NUL form is the same head with every line ending transcribed:
        // each line NUL-terminated, the last terminator doubled by the empty
        // trailing string the form carries.
        let wire = "HTTP/1.1 203 Non-Authoritative\r\nContent-Length: 11\r\nContent-Type: text/plain\r\nX-Server: fixture\r\n";
        let expected = wire.replace("\r\n", "\0");
        let units = expected.encode_utf16().count();
        let required = ((units + 1) * 2) as u32;
        for (buffer, capacity) in [(0u64, 0u32), (0x2a00, required - 2)] {
            fixture.memory.write_u32(0x2908, capacity).unwrap();
            assert_eq!(
                fixture.call(
                    "WinHttpQueryHeaders",
                    &[
                        request,
                        WINHTTP_QUERY_RAW_HEADERS as u64,
                        0,
                        buffer,
                        0x2908,
                        0
                    ]
                ),
                0
            );
            assert_eq!(fixture.state.last_error(0), ERROR_INSUFFICIENT_BUFFER);
            assert_eq!(fixture.memory.read_u32(0x2908).unwrap(), required);
        }
        fixture.memory.write_u32(0x2908, required).unwrap();
        assert_eq!(
            fixture.call(
                "WinHttpQueryHeaders",
                &[
                    request,
                    WINHTTP_QUERY_RAW_HEADERS as u64,
                    0,
                    0x2a00,
                    0x2908,
                    0
                ]
            ),
            1
        );
        assert_eq!(fixture.memory.read_u32(0x2908).unwrap(), (units * 2) as u32);
        let mut bytes = vec![0u8; units * 2 + 2];
        fixture.memory.read_bytes(0x2a00, &mut bytes).unwrap();
        let (words, _) = bytes.as_chunks::<2>();
        let text = String::from_utf16(
            &words
                .iter()
                .copied()
                .map(u16::from_le_bytes)
                .collect::<Vec<_>>(),
        )
        .unwrap();
        assert_eq!(text, format!("{expected}\0"));
        server.join().unwrap();
    }

    #[test]
    fn custom_named_header_queries_match_case_insensitively_with_textual_sizing() {
        let (port, _captured, server) = serve_once(
            b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nX-Server: fixture\r\nX-MixedCase: Value-Here\r\n\r\n",
        );
        let mut fixture = Fixture::new();
        let request = open_loopback_request(&mut fixture, port);
        assert_eq!(
            fixture.call("WinHttpSendRequest", &[request, 0, 0, 0, 0, 0, 0]),
            1
        );
        assert_eq!(fixture.call("WinHttpReceiveResponse", &[request, 0]), 1);
        write_wide(&mut fixture.memory, 0x2700, "x-mixedcase");
        // Sizing reports the required byte count including the terminator.
        fixture.memory.write_u32(0x2908, 0).unwrap();
        assert_eq!(
            fixture.call(
                "WinHttpQueryHeaders",
                &[request, WINHTTP_QUERY_CUSTOM as u64, 0x2700, 0, 0x2908, 0]
            ),
            0
        );
        assert_eq!(fixture.state.last_error(0), ERROR_INSUFFICIENT_BUFFER);
        assert_eq!(fixture.memory.read_u32(0x2908).unwrap(), 11 * 2);
        fixture.memory.write_u32(0x2908, 11 * 2).unwrap();
        assert_eq!(
            fixture.call(
                "WinHttpQueryHeaders",
                &[
                    request,
                    WINHTTP_QUERY_CUSTOM as u64,
                    0x2700,
                    0x2a00,
                    0x2908,
                    0
                ]
            ),
            1
        );
        assert_eq!(fixture.memory.read_u32(0x2908).unwrap(), 10 * 2);
        let mut bytes = vec![0u8; 20];
        fixture.memory.read_bytes(0x2a00, &mut bytes).unwrap();
        let (words, _) = bytes.as_chunks::<2>();
        let text = String::from_utf16(
            &words
                .iter()
                .copied()
                .map(u16::from_le_bytes)
                .collect::<Vec<_>>(),
        )
        .unwrap();
        assert_eq!(text, "Value-Here");
        // A missing header reports the documented not-found error.
        write_wide(&mut fixture.memory, 0x2700, "X-Absent");
        fixture.memory.write_u32(0x2908, 64).unwrap();
        assert_eq!(
            fixture.call(
                "WinHttpQueryHeaders",
                &[
                    request,
                    WINHTTP_QUERY_CUSTOM as u64,
                    0x2700,
                    0x2a00,
                    0x2908,
                    0
                ]
            ),
            0
        );
        assert_eq!(fixture.state.last_error(0), ERROR_WINHTTP_HEADER_NOT_FOUND);
        // Invalid names and misplaced arguments fail explicitly.
        for (name, level) in [
            ("", WINHTTP_QUERY_CUSTOM),
            ("bad name", WINHTTP_QUERY_CUSTOM),
            ("X-Ok", WINHTTP_QUERY_STATUS_CODE),
        ] {
            write_wide(&mut fixture.memory, 0x2700, name);
            assert_eq!(
                fixture.call(
                    "WinHttpQueryHeaders",
                    &[request, level as u64, 0x2700, 0x2a00, 0x2908, 0]
                ),
                0
            );
            assert_eq!(fixture.state.last_error(0), ERROR_INVALID_PARAMETER);
        }
        server.join().unwrap();
    }

    #[test]
    fn disable_redirects_exposes_the_first_response_only_for_that_request() {
        const DISABLE_FEATURE: u64 = 63;
        const DISABLE_REDIRECTS: u32 = 2;
        const REDIRECT: &[u8] =
            b"HTTP/1.1 302 Found\r\nContent-Length: 3\r\nLocation: /target\r\n\r\nold";
        let (port, captured, server) = serve_chain(&[
            REDIRECT,
            REDIRECT,
            b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\nnew",
        ]);
        let mut fixture = Fixture::new();
        write_loopback_host(&mut fixture);
        let session = fixture.open_session();
        let connection = fixture.call("WinHttpConnect", &[session, 0x2100, u64::from(port), 0]);
        assert_ne!(connection, 0);
        let open = [connection, 0x2200, 0x2300, 0, 0, 0, 0];
        let disabled = fixture.call("WinHttpOpenRequest", &open);
        let default = fixture.call("WinHttpOpenRequest", &open);
        assert_ne!(disabled, 0);
        assert_ne!(default, 0);

        fixture.memory.write_u32(0x2910, DISABLE_REDIRECTS).unwrap();
        assert_eq!(
            fixture.call("WinHttpSetOption", &[disabled, DISABLE_FEATURE, 0x2910, 4]),
            1,
            "request opts out of automatic redirects"
        );
        for (handle, buffer, length, error) in [
            (0, 0x2910, 4, ERROR_INVALID_HANDLE),
            (session, 0x2910, 4, ERROR_WINHTTP_INCORRECT_HANDLE_TYPE),
            (connection, 0x2910, 4, ERROR_WINHTTP_INCORRECT_HANDLE_TYPE),
            (disabled, 0, 4, ERROR_INVALID_PARAMETER),
            (disabled, 0x2910, 8, ERROR_INVALID_PARAMETER),
        ] {
            assert_eq!(
                fixture.call(
                    "WinHttpSetOption",
                    &[handle, DISABLE_FEATURE, buffer, length]
                ),
                0
            );
            assert_eq!(fixture.state.last_error(0), error);
        }
        for (mask, error) in [
            (0, ERROR_INVALID_PARAMETER),
            (DISABLE_REDIRECTS | 1, ERROR_NOT_SUPPORTED),
        ] {
            fixture.memory.write_u32(0x2910, mask).unwrap();
            assert_eq!(
                fixture.call("WinHttpSetOption", &[default, DISABLE_FEATURE, 0x2910, 4]),
                0
            );
            assert_eq!(fixture.state.last_error(0), error);
        }

        for (request, status, body, connections) in
            [(disabled, 302, b"old", 1), (default, 200, b"new", 3)]
        {
            assert_eq!(
                fixture.call("WinHttpSendRequest", &[request, 0, 0, 0, 0, 0, 0]),
                1
            );
            if request == disabled {
                fixture.memory.write_u32(0x2910, DISABLE_REDIRECTS).unwrap();
                assert_eq!(
                    fixture.call("WinHttpSetOption", &[request, DISABLE_FEATURE, 0x2910, 4]),
                    0
                );
                assert_eq!(
                    fixture.state.last_error(0),
                    ERROR_WINHTTP_INCORRECT_HANDLE_STATE
                );
            }
            assert_eq!(fixture.call("WinHttpReceiveResponse", &[request, 0]), 1);
            fixture.memory.write_u32(0x2908, 4).unwrap();
            assert_eq!(
                fixture.call(
                    "WinHttpQueryHeaders",
                    &[
                        request,
                        u64::from(WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER),
                        0,
                        0x2900,
                        0x2908,
                        0,
                    ]
                ),
                1
            );
            assert_eq!(fixture.memory.read_u32(0x2900).unwrap(), status);
            if request == disabled {
                write_wide(&mut fixture.memory, 0x2700, "Location");
                fixture.memory.write_u32(0x2908, 16).unwrap();
                assert_eq!(
                    fixture.call(
                        "WinHttpQueryHeaders",
                        &[
                            request,
                            u64::from(WINHTTP_QUERY_CUSTOM),
                            0x2700,
                            0x2a00,
                            0x2908,
                            0
                        ]
                    ),
                    1
                );
                assert_eq!(fixture.memory.read_u32(0x2908).unwrap(), 14);
                let mut location = [0; 16];
                fixture.memory.read_bytes(0x2a00, &mut location).unwrap();
                assert_eq!(&location, b"/\0t\0a\0r\0g\0e\0t\0\0\0");
            }
            let mut read = 0;
            while read < 3 {
                assert_eq!(
                    fixture.call(
                        "WinHttpReadData",
                        &[request, 0x2a00 + read, 3 - read, 0x2914]
                    ),
                    1
                );
                let count = u64::from(fixture.memory.read_u32(0x2914).unwrap());
                assert!((1..=3 - read).contains(&count));
                read += count;
            }
            let mut bytes = [0; 3];
            fixture.memory.read_bytes(0x2a00, &mut bytes).unwrap();
            assert_eq!(&bytes, body);
            assert_eq!(captured.lock().unwrap().len(), connections);
        }
        server.join().unwrap();
        let wires = captured.lock().unwrap();
        assert!(wires[0].starts_with(b"GET /fixture HTTP/1.1\r\n"));
        assert!(wires[1].starts_with(b"GET /fixture HTTP/1.1\r\n"));
        assert!(wires[2].starts_with(b"GET /target HTTP/1.1\r\n"));
    }

    #[test]
    fn absolute_redirects_are_followed_to_the_final_response() {
        // The absolute location needs the port before the responses exist, so
        // the listener is bound first and driven explicitly.
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let first: &'static [u8] = Box::leak(
            format!(
                "HTTP/1.1 301 Moved\r\nContent-Length: 0\r\nLocation: http://127.0.0.1:{port}/final?x=1\r\n\r\n"
            )
            .into_bytes()
            .into_boxed_slice(),
        );
        let responses: &'static [&'static [u8]] = Box::leak(Box::new([
            first,
            b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nhi" as &[u8],
        ]));
        let (captured, server) = serve_chain_on(listener, responses);
        let mut fixture = Fixture::new();
        let request = open_loopback_request(&mut fixture, port);
        assert_eq!(
            fixture.call("WinHttpSendRequest", &[request, 0, 0, 0, 0, 0, 0]),
            1
        );
        assert_eq!(fixture.call("WinHttpReceiveResponse", &[request, 0]), 1);
        fixture.memory.write_u32(0x2908, 4).unwrap();
        assert_eq!(
            fixture.call(
                "WinHttpQueryHeaders",
                &[
                    request,
                    (WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER) as u64,
                    0,
                    0x2900,
                    0x2908,
                    0,
                ]
            ),
            1
        );
        assert_eq!(fixture.memory.read_u32(0x2900).unwrap(), 200);
        server.join().unwrap();
        let wires = captured.lock().unwrap().clone();
        assert_eq!(wires.len(), 2);
        assert!(String::from_utf8_lossy(&wires[0]).starts_with("GET /fixture HTTP/1.1\r\n"));
        assert!(String::from_utf8_lossy(&wires[1]).starts_with("GET /final?x=1 HTTP/1.1\r\n"));
    }

    #[test]
    fn a_302_redirect_rewrites_post_to_get_and_drops_the_body() {
        let (port, captured, server) = serve_chain(&[
            b"HTTP/1.1 302 Redirect\r\nContent-Length: 0\r\nLocation: /target\r\n\r\n",
            b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n",
        ]);
        let mut fixture = Fixture::new();
        write_wide(&mut fixture.memory, 0x2200, "POST");
        let request = open_loopback_request(&mut fixture, port);
        fixture.memory.write_bytes(0x2800, b"data").unwrap();
        assert_eq!(
            fixture.call("WinHttpSendRequest", &[request, 0, 0, 0x2800, 4, 4, 0]),
            1
        );
        assert_eq!(fixture.call("WinHttpReceiveResponse", &[request, 0]), 1);
        server.join().unwrap();
        let wires = captured.lock().unwrap().clone();
        assert_eq!(wires.len(), 2);
        assert!(String::from_utf8_lossy(&wires[0]).starts_with("POST /fixture HTTP/1.1\r\n"));
        let second = String::from_utf8_lossy(&wires[1]).into_owned();
        assert!(
            second.starts_with("POST /target HTTP/1.1\r\n")
                || second.starts_with("GET /target HTTP/1.1\r\n")
        );
        assert!(
            second.starts_with("GET /target HTTP/1.1\r\n"),
            "POST rewrites to GET: {second}"
        );
        assert!(!second.contains("Content-Length"));
        assert!(!second.ends_with("data"));
    }

    #[test]
    fn a_307_redirect_preserves_the_verb_and_replays_the_body() {
        let (port, captured, server) = serve_chain(&[
            b"HTTP/1.1 307 Keep Verb\r\nContent-Length: 0\r\nLocation: /target\r\n\r\n",
            b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n",
        ]);
        let mut fixture = Fixture::new();
        write_wide(&mut fixture.memory, 0x2200, "POST");
        let request = open_loopback_request(&mut fixture, port);
        fixture.memory.write_bytes(0x2800, b"data").unwrap();
        assert_eq!(
            fixture.call("WinHttpSendRequest", &[request, 0, 0, 0x2800, 4, 4, 0]),
            1
        );
        assert_eq!(fixture.call("WinHttpReceiveResponse", &[request, 0]), 1);
        server.join().unwrap();
        let wires = captured.lock().unwrap().clone();
        assert_eq!(wires.len(), 2);
        let second = String::from_utf8_lossy(&wires[1]).into_owned();
        assert!(second.starts_with("POST /target HTTP/1.1\r\n"), "{second}");
        assert!(second.contains("Content-Length: 4\r\n"));
        assert!(wires[1].ends_with(b"data"));
    }

    #[test]
    fn redirect_loops_https_targets_and_missing_locations_fail_honestly() {
        // A missing Location header on a redirect status fails the request.
        let (port, _captured, server) =
            serve_chain(&[b"HTTP/1.1 301 Moved\r\nContent-Length: 0\r\n\r\n"]);
        let mut fixture = Fixture::new();
        let request = open_loopback_request(&mut fixture, port);
        assert_eq!(
            fixture.call("WinHttpSendRequest", &[request, 0, 0, 0, 0, 0, 0]),
            1
        );
        assert_eq!(fixture.call("WinHttpReceiveResponse", &[request, 0]), 0);
        assert_eq!(fixture.state.last_error(0), ERROR_WINHTTP_HEADER_NOT_FOUND);
        server.join().unwrap();
        // An HTTPS target cannot be followed because TLS is unsupported.
        let (port, _captured, server) = serve_chain(&[
            b"HTTP/1.1 301 Moved\r\nContent-Length: 0\r\nLocation: https://example.test/\r\n\r\n",
        ]);
        let mut fixture = Fixture::new();
        let request = open_loopback_request(&mut fixture, port);
        assert_eq!(
            fixture.call("WinHttpSendRequest", &[request, 0, 0, 0, 0, 0, 0]),
            1
        );
        assert_eq!(fixture.call("WinHttpReceiveResponse", &[request, 0]), 0);
        assert_eq!(fixture.state.last_error(0), ERROR_WINHTTP_REDIRECT_FAILED);
        server.join().unwrap();
    }

    #[test]
    fn redirect_references_reject_malformed_authorities_and_unsupported_schemes() {
        let mut transport = TransportState::new(None, None, Vec::new());
        transport.server = "localhost".to_owned();
        transport.port = 12345;
        transport.object_name = "/dir/page".to_owned();
        for location in [
            "http:example.invalid",
            "http:/example.invalid/path",
            "http://",
            "http://[::1/path",
            "http://localhost:65536/",
            "http://localhost:0/",
            "http://user@localhost/",
            "http://user:password@localhost/",
            "https://localhost/",
            "ftp://localhost/",
            "//localhost/path",
            "\\example.invalid\\path",
            "/dir\\path",
            "sibling\\path",
        ] {
            assert_eq!(
                resolve_redirect(&mut transport, location),
                Err(ERROR_WINHTTP_REDIRECT_FAILED),
                "{location}"
            );
            assert_eq!(transport.server, "localhost");
            assert_eq!(transport.port, 12345);
            assert_eq!(transport.object_name, "/dir/page");
        }
        for (location, expected) in [
            ("sibling?key=a:b", "/dir/sibling?key=a:b"),
            ("segment/a:b", "/dir/segment/a:b"),
            ("/root/a:b", "/root/a:b"),
        ] {
            transport.object_name = "/dir/page".to_owned();
            assert_eq!(resolve_redirect(&mut transport, location), Ok(()));
            assert_eq!(transport.server, "localhost");
            assert_eq!(transport.port, 12345);
            assert_eq!(transport.object_name, expected);
        }
        assert_eq!(
            resolve_redirect(&mut transport, "http://127.0.0.1?x=1"),
            Ok(())
        );
        assert_eq!(transport.server, "127.0.0.1");
        assert_eq!(transport.port, 80);
        assert_eq!(transport.object_name, "/?x=1");
    }

    #[test]
    fn disabled_external_redirect_exposes_the_original_response() {
        const LOCATION: &str = "http://192.0.2.1/";
        let (port, captured, server) = serve_once(
            b"HTTP/1.1 302 Found\r\nContent-Length: 3\r\nLocation: http://192.0.2.1/\r\n\r\nold",
        );
        let mut fixture = Fixture::new();
        let request = open_loopback_request(&mut fixture, port);
        fixture
            .memory
            .write_u32(0x2910, WINHTTP_DISABLE_REDIRECTS)
            .unwrap();
        assert_eq!(
            fixture.call(
                "WinHttpSetOption",
                &[
                    request,
                    u64::from(WINHTTP_OPTION_DISABLE_FEATURE),
                    0x2910,
                    4
                ]
            ),
            1
        );
        assert_eq!(
            fixture.call("WinHttpSendRequest", &[request, 0, 0, 0, 0, 0, 0]),
            1
        );
        assert_eq!(fixture.call("WinHttpReceiveResponse", &[request, 0]), 1);
        fixture.memory.write_u32(0x2908, 4).unwrap();
        assert_eq!(
            fixture.call(
                "WinHttpQueryHeaders",
                &[
                    request,
                    u64::from(WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER),
                    0,
                    0x2900,
                    0x2908,
                    0
                ]
            ),
            1
        );
        assert_eq!(fixture.memory.read_u32(0x2900).unwrap(), 302);
        write_wide(&mut fixture.memory, 0x2700, "Location");
        fixture.memory.write_u32(0x2908, 64).unwrap();
        assert_eq!(
            fixture.call(
                "WinHttpQueryHeaders",
                &[
                    request,
                    u64::from(WINHTTP_QUERY_CUSTOM),
                    0x2700,
                    0x2a00,
                    0x2908,
                    0
                ]
            ),
            1
        );
        assert_eq!(
            read_test_wide(
                &fixture.memory,
                0x2a00,
                fixture.memory.read_u32(0x2908).unwrap()
            ),
            LOCATION
        );
        let mut read = 0;
        while read < 3 {
            assert_eq!(
                fixture.call(
                    "WinHttpReadData",
                    &[request, 0x2a00 + read, 3 - read, 0x2914]
                ),
                1
            );
            let count = u64::from(fixture.memory.read_u32(0x2914).unwrap());
            assert!((1..=3 - read).contains(&count));
            read += count;
        }
        let mut body = [0; 3];
        fixture.memory.read_bytes(0x2a00, &mut body).unwrap();
        assert_eq!(&body, b"old");
        server.join().unwrap();
        assert!(
            captured
                .lock()
                .unwrap()
                .starts_with(b"GET /fixture HTTP/1.1\r\n")
        );
    }

    #[test]
    fn external_redirect_is_refused_without_exposing_a_response() {
        let (port, captured, server) = serve_chain(&[
            b"HTTP/1.1 302 Redirect\r\nContent-Length: 0\r\nLocation: http://192.0.2.1/\r\n\r\n",
        ]);
        let mut fixture = Fixture::new();
        let request = open_loopback_request(&mut fixture, port);
        assert_eq!(
            fixture.call("WinHttpSetTimeouts", &[request, 50, 50, 1000, 1000]),
            1
        );
        assert_eq!(
            fixture.call("WinHttpSendRequest", &[request, 0, 0, 0, 0, 0, 0]),
            1
        );
        assert_eq!(fixture.call("WinHttpReceiveResponse", &[request, 0]), 0);
        assert_eq!(fixture.state.last_error(0), ERROR_WINHTTP_CANNOT_CONNECT);
        assert_eq!(fixture.call("WinHttpReceiveResponse", &[request, 0]), 0);
        assert_eq!(
            fixture.state.last_error(0),
            ERROR_WINHTTP_INCORRECT_HANDLE_STATE
        );
        assert_eq!(
            fixture.call("WinHttpQueryDataAvailable", &[request, 0x2900]),
            0
        );
        assert_eq!(
            fixture.state.last_error(0),
            ERROR_WINHTTP_INCORRECT_HANDLE_STATE
        );
        server.join().unwrap();
        assert_eq!(captured.lock().unwrap().len(), 1);
    }

    #[test]
    fn network_path_redirect_is_refused() {
        let (port, captured, server) = serve_once(
            b"HTTP/1.1 302 Redirect\r\nContent-Length: 0\r\nLocation: //example.invalid/\r\n\r\n",
        );
        let mut fixture = Fixture::new();
        let request = open_loopback_request(&mut fixture, port);
        assert_eq!(
            fixture.call("WinHttpSendRequest", &[request, 0, 0, 0, 0, 0, 0]),
            1
        );
        assert_eq!(fixture.call("WinHttpReceiveResponse", &[request, 0]), 0);
        assert_eq!(fixture.state.last_error(0), ERROR_WINHTTP_REDIRECT_FAILED);
        server.join().unwrap();
        assert!(
            captured
                .lock()
                .unwrap()
                .starts_with(b"GET /fixture HTTP/1.1\r\n")
        );
    }

    #[test]
    fn parent_relative_redirects_resolve_against_the_current_path() {
        let (port, captured, server) = serve_chain(&[
            b"HTTP/1.1 302 Redirect\r\nContent-Length: 0\r\nLocation: sibling?q=2\r\n\r\n",
            b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n",
        ]);
        let mut fixture = Fixture::new();
        write_loopback_host(&mut fixture);
        let session = fixture.open_session();
        let connection = fixture.call("WinHttpConnect", &[session, 0x2100, port as u64, 0]);
        assert_ne!(connection, 0);
        write_wide(&mut fixture.memory, 0x2300, "/dir/page");
        let request = fixture.call("WinHttpOpenRequest", &[connection, 0, 0x2300, 0, 0, 0, 0]);
        assert_ne!(request, 0);
        assert_eq!(
            fixture.call("WinHttpSendRequest", &[request, 0, 0, 0, 0, 0, 0]),
            1
        );
        assert_eq!(fixture.call("WinHttpReceiveResponse", &[request, 0]), 1);
        server.join().unwrap();
        let wires = captured.lock().unwrap().clone();
        assert_eq!(wires.len(), 2);
        assert!(
            String::from_utf8_lossy(&wires[1]).starts_with("GET /dir/sibling?q=2 HTTP/1.1\r\n"),
            "{}",
            String::from_utf8_lossy(&wires[1])
        );
    }

    #[test]
    fn transport_state_is_enforced_before_network_use() {
        let mut fixture = Fixture::new();
        let (_session, connection) = fixture.open_connection();
        let request = fixture.call("WinHttpOpenRequest", &[connection, 0, 0, 0, 0, 0, 0]);
        assert_eq!(fixture.call("WinHttpReceiveResponse", &[request, 0]), 0);
        assert_eq!(
            fixture.state.last_error(0),
            ERROR_WINHTTP_INCORRECT_HANDLE_STATE
        );
        assert_eq!(
            fixture.call("WinHttpReadData", &[request, 0x2a00, 1, 0x2914]),
            0
        );
        assert_eq!(
            fixture.state.last_error(0),
            ERROR_WINHTTP_INCORRECT_HANDLE_STATE
        );
        fixture.memory.write_u32(0x2908, 4).unwrap();
        assert_eq!(
            fixture.call(
                "WinHttpQueryHeaders",
                &[
                    request,
                    (WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER) as u64,
                    0,
                    0x2900,
                    0x2908,
                    0,
                ]
            ),
            0
        );
        assert_eq!(
            fixture.state.last_error(0),
            ERROR_WINHTTP_INCORRECT_HANDLE_STATE
        );
    }

    #[test]
    fn chunked_response_is_decoded_incrementally() {
        let (port, _captured, server) = serve_once(
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n6;extension=yes\r\n WORLD\r\n0\r\nX-Checksum: yes\r\n\r\n",
        );
        let mut fixture = Fixture::new();
        let request = open_loopback_request(&mut fixture, port);
        assert_eq!(
            fixture.call("WinHttpSendRequest", &[request, 0, 0, 0, 0, 0, 0]),
            1
        );
        assert_eq!(fixture.call("WinHttpReceiveResponse", &[request, 0]), 1);
        fixture.memory.write_u32(0x2958, 4).unwrap();
        assert_eq!(
            fixture.call(
                "WinHttpQueryHeaders",
                &[
                    request,
                    (WINHTTP_QUERY_CONTENT_LENGTH | WINHTTP_QUERY_FLAG_NUMBER) as u64,
                    0,
                    0x3020,
                    0x2958,
                    0,
                ]
            ),
            0
        );
        assert_eq!(fixture.state.last_error(0), ERROR_WINHTTP_HEADER_NOT_FOUND);
        assert_eq!(
            fixture.call("WinHttpQueryDataAvailable", &[request, 0x2910]),
            1
        );
        assert!(fixture.memory.read_u32(0x2910).unwrap() > 0);
        assert_eq!(
            fixture.call("WinHttpReadData", &[request, 0x2a00, 4, 0x2914]),
            1
        );
        assert_eq!(fixture.memory.read_u32(0x2914).unwrap(), 4);
        let mut first = [0; 4];
        fixture.memory.read_bytes(0x2a00, &mut first).unwrap();
        assert_eq!(&first, b"hell");
        assert_eq!(
            fixture.call("WinHttpReadData", &[request, 0x2a10, 32, 0x2914]),
            1
        );
        assert_eq!(fixture.memory.read_u32(0x2914).unwrap(), 7);
        let mut rest = [0; 7];
        fixture.memory.read_bytes(0x2a10, &mut rest).unwrap();
        assert_eq!(&rest, b"o WORLD");
        assert_eq!(
            fixture.call("WinHttpReadData", &[request, 0x2a20, 8, 0x2914]),
            1
        );
        assert_eq!(fixture.memory.read_u32(0x2914).unwrap(), 0);
        server.join().unwrap();
    }

    #[test]
    fn malformed_chunked_response_fails_during_body_read() {
        let (port, _captured, server) = serve_once(
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nnot-hex\r\nhello\r\n0\r\n\r\n",
        );
        let mut fixture = Fixture::new();
        let request = open_loopback_request(&mut fixture, port);
        assert_eq!(
            fixture.call("WinHttpSendRequest", &[request, 0, 0, 0, 0, 0, 0]),
            1
        );
        assert_eq!(fixture.call("WinHttpReceiveResponse", &[request, 0]), 1);
        assert_eq!(
            fixture.call("WinHttpReadData", &[request, 0x2a00, 8, 0x2914]),
            0
        );
        assert_eq!(
            fixture.state.last_error(0),
            ERROR_WINHTTP_INVALID_SERVER_RESPONSE
        );
        server.join().unwrap();
    }

    #[test]
    fn malformed_response_fails_without_reporting_a_status() {
        let (port, _captured, server) = serve_once(b"this is not HTTP\r\n\r\n");
        let mut fixture = Fixture::new();
        let request = open_loopback_request(&mut fixture, port);
        assert_eq!(
            fixture.call("WinHttpSendRequest", &[request, 0, 0, 0, 0, 0, 0]),
            1
        );
        assert_eq!(fixture.call("WinHttpReceiveResponse", &[request, 0]), 0);
        assert_eq!(
            fixture.state.last_error(0),
            ERROR_WINHTTP_INVALID_SERVER_RESPONSE
        );
        server.join().unwrap();
    }

    #[test]
    fn connection_failure_is_reported_without_a_response_state() {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let mut fixture = Fixture::new();
        let request = open_loopback_request(&mut fixture, port);
        assert_eq!(
            fixture.call("WinHttpSendRequest", &[request, 0, 0, 0, 0, 0, 0]),
            0
        );
        assert_eq!(fixture.state.last_error(0), ERROR_WINHTTP_CANNOT_CONNECT);
        assert_eq!(fixture.call("WinHttpReceiveResponse", &[request, 0]), 0);
        assert_eq!(
            fixture.state.last_error(0),
            ERROR_WINHTTP_INCORRECT_HANDLE_STATE
        );
    }

    #[test]
    fn query_headers_converts_documented_date_headers_to_system_time() {
        let (port, _, server) = serve_once(
            b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nDate: Sun, 06 Nov 1994 08:49:37 GMT\r\nExpires: Sunday, 06-Nov-94 08:49:37 GMT\r\nLast-Modified: Sun Nov  6 08:49:37 1994\r\n\r\n",
        );
        let mut fixture = Fixture::new();
        let request = open_loopback_request(&mut fixture, port);
        assert_eq!(
            fixture.call("WinHttpSendRequest", &[request, 0, 0, 0, 0, 0, 0]),
            1
        );
        assert_eq!(fixture.call("WinHttpReceiveResponse", &[request, 0]), 1);
        server.join().unwrap();

        for (level, expected) in [
            (WINHTTP_QUERY_DATE, [1994, 11, 0, 6, 8, 49, 37, 0]),
            (WINHTTP_QUERY_EXPIRES, [1994, 11, 0, 6, 8, 49, 37, 0]),
            (WINHTTP_QUERY_LAST_MODIFIED, [1994, 11, 0, 6, 8, 49, 37, 0]),
        ] {
            fixture.memory.write_u32(0x2908, 0).unwrap();
            assert_eq!(
                fixture.call(
                    "WinHttpQueryHeaders",
                    &[
                        request,
                        (level | WINHTTP_QUERY_FLAG_SYSTEMTIME) as u64,
                        0,
                        0,
                        0x2908,
                        0,
                    ]
                ),
                0
            );
            assert_eq!(fixture.state.last_error(0), ERROR_INSUFFICIENT_BUFFER);
            assert_eq!(fixture.memory.read_u32(0x2908).unwrap(), 16);

            fixture.memory.write_u32(0x2908, 15).unwrap();
            assert_eq!(
                fixture.call(
                    "WinHttpQueryHeaders",
                    &[
                        request,
                        (level | WINHTTP_QUERY_FLAG_SYSTEMTIME) as u64,
                        0,
                        0x2a00,
                        0x2908,
                        0,
                    ]
                ),
                0
            );
            assert_eq!(fixture.state.last_error(0), ERROR_INSUFFICIENT_BUFFER);
            assert_eq!(fixture.memory.read_u32(0x2908).unwrap(), 16);

            fixture.memory.write_bytes(0x2a00, &[0xaa; 16]).unwrap();
            fixture.memory.write_u32(0x2908, 16).unwrap();
            assert_eq!(
                fixture.call(
                    "WinHttpQueryHeaders",
                    &[
                        request,
                        (level | WINHTTP_QUERY_FLAG_SYSTEMTIME) as u64,
                        0,
                        0x2a00,
                        0x2908,
                        0,
                    ]
                ),
                1
            );
            assert_eq!(fixture.memory.read_u32(0x2908).unwrap(), 16);
            assert_eq!(read_test_system_time(&fixture.memory, 0x2a00), expected);
        }
    }

    #[test]
    fn query_headers_system_time_reports_missing_and_malformed_dates() {
        for (response, level, error) in [
            (
                &b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n"[..],
                WINHTTP_QUERY_DATE,
                ERROR_WINHTTP_HEADER_NOT_FOUND,
            ),
            (
                &b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nDate: not-a-date\r\n\r\n"[..],
                WINHTTP_QUERY_DATE,
                ERROR_WINHTTP_INVALID_SERVER_RESPONSE,
            ),
            (
                &b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nExpires: Sun, 29 Feb 2023 08:49:37 GMT\r\n\r\n"[..],
                WINHTTP_QUERY_EXPIRES,
                ERROR_WINHTTP_INVALID_SERVER_RESPONSE,
            ),
        ] {
            let (port, _, server) = serve_once(response);
            let mut fixture = Fixture::new();
            let request = open_loopback_request(&mut fixture, port);
            assert_eq!(
                fixture.call("WinHttpSendRequest", &[request, 0, 0, 0, 0, 0, 0]),
                1
            );
            assert_eq!(fixture.call("WinHttpReceiveResponse", &[request, 0]), 1);
            server.join().unwrap();
            fixture.memory.write_u32(0x2908, 16).unwrap();
            fixture.memory.write_bytes(0x2a00, &[0xaa; 16]).unwrap();
            assert_eq!(
                fixture.call(
                    "WinHttpQueryHeaders",
                    &[
                        request,
                        (level | WINHTTP_QUERY_FLAG_SYSTEMTIME) as u64,
                        0,
                        0x2a00,
                        0x2908,
                        0,
                    ]
                ),
                0
            );
            assert_eq!(fixture.state.last_error(0), error);
            assert_eq!(read_test_system_time(&fixture.memory, 0x2a00), [0xaaaa; 8]);
        }
    }

    #[test]
    fn query_headers_reads_documented_date_headers_as_text() {
        let (port, _, server) = serve_once(
            b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nDate: Sun, 06 Nov 1994 08:49:37 GMT\r\nExpires: Sunday, 06-Nov-94 08:49:37 GMT\r\nLast-Modified: Sun Nov  6 08:49:37 1994\r\n\r\n",
        );
        let mut fixture = Fixture::new();
        let request = open_loopback_request(&mut fixture, port);
        assert_eq!(
            fixture.call("WinHttpSendRequest", &[request, 0, 0, 0, 0, 0, 0]),
            1
        );
        assert_eq!(fixture.call("WinHttpReceiveResponse", &[request, 0]), 1);
        server.join().unwrap();

        for (level, text) in [
            (WINHTTP_QUERY_DATE, "Sun, 06 Nov 1994 08:49:37 GMT"),
            (WINHTTP_QUERY_EXPIRES, "Sunday, 06-Nov-94 08:49:37 GMT"),
            (WINHTTP_QUERY_LAST_MODIFIED, "Sun Nov  6 08:49:37 1994"),
        ] {
            let required = ((text.len() + 1) * 2) as u32;
            let success_len = (text.len() * 2) as u32;
            fixture.memory.write_u32(0x2908, 0).unwrap();
            assert_eq!(
                fixture.call(
                    "WinHttpQueryHeaders",
                    &[request, u64::from(level), 0, 0, 0x2908, 0]
                ),
                0
            );
            assert_eq!(fixture.state.last_error(0), ERROR_INSUFFICIENT_BUFFER);
            assert_eq!(fixture.memory.read_u32(0x2908).unwrap(), required);

            fixture.memory.write_u32(0x2908, required - 1).unwrap();
            assert_eq!(
                fixture.call(
                    "WinHttpQueryHeaders",
                    &[request, u64::from(level), 0, 0x2a00, 0x2908, 0]
                ),
                0
            );
            assert_eq!(fixture.state.last_error(0), ERROR_INSUFFICIENT_BUFFER);
            assert_eq!(fixture.memory.read_u32(0x2908).unwrap(), required);

            fixture.memory.write_bytes(0x2a00, &[0xaa; 128]).unwrap();
            fixture.memory.write_u32(0x2908, required).unwrap();
            assert_eq!(
                fixture.call(
                    "WinHttpQueryHeaders",
                    &[request, u64::from(level), 0, 0x2a00, 0x2908, 0]
                ),
                1
            );
            assert_eq!(fixture.memory.read_u32(0x2908).unwrap(), success_len);
            assert_eq!(read_test_wide(&fixture.memory, 0x2a00, success_len), text);
            assert_eq!(
                fixture
                    .memory
                    .read_u16(0x2a00 + u64::from(success_len))
                    .unwrap(),
                0
            );
        }
    }

    #[test]
    fn query_headers_textual_date_reports_missing_header_and_incomplete_response() {
        let (port, _, server) = serve_once(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n");
        let mut fixture = Fixture::new();
        let request = open_loopback_request(&mut fixture, port);
        fixture.memory.write_u32(0x2908, 128).unwrap();
        assert_eq!(
            fixture.call(
                "WinHttpQueryHeaders",
                &[request, u64::from(WINHTTP_QUERY_DATE), 0, 0x2a00, 0x2908, 0,]
            ),
            0
        );
        assert_eq!(
            fixture.state.last_error(0),
            ERROR_WINHTTP_INCORRECT_HANDLE_STATE
        );
        assert_eq!(
            fixture.call("WinHttpSendRequest", &[request, 0, 0, 0, 0, 0, 0]),
            1
        );
        assert_eq!(fixture.call("WinHttpReceiveResponse", &[request, 0]), 1);
        server.join().unwrap();
        assert_eq!(
            fixture.call(
                "WinHttpQueryHeaders",
                &[request, u64::from(WINHTTP_QUERY_DATE), 0, 0x2a00, 0x2908, 0,]
            ),
            0
        );
        assert_eq!(fixture.state.last_error(0), ERROR_WINHTTP_HEADER_NOT_FOUND);
    }

    #[test]
    fn query_headers_system_time_rejects_unsupported_forms_and_incomplete_responses() {
        let mut fixture = Fixture::new();
        let (_session, connection) = fixture.open_connection();
        let request = fixture.call("WinHttpOpenRequest", &[connection, 0, 0, 0, 0, 0, 0]);
        fixture.memory.write_u32(0x2908, 16).unwrap();
        for level in [
            WINHTTP_QUERY_CONTENT_TYPE | WINHTTP_QUERY_FLAG_SYSTEMTIME,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_SYSTEMTIME,
            WINHTTP_QUERY_DATE | WINHTTP_QUERY_FLAG_SYSTEMTIME | WINHTTP_QUERY_FLAG_NUMBER,
        ] {
            assert_eq!(
                fixture.call(
                    "WinHttpQueryHeaders",
                    &[request, u64::from(level), 0, 0x2a00, 0x2908, 0]
                ),
                0,
                "{level:#x}"
            );
            assert_eq!(fixture.state.last_error(0), ERROR_NOT_SUPPORTED);
        }
        assert_eq!(
            fixture.call(
                "WinHttpQueryHeaders",
                &[
                    request,
                    (WINHTTP_QUERY_DATE | WINHTTP_QUERY_FLAG_SYSTEMTIME) as u64,
                    0,
                    0x2a00,
                    0x2908,
                    0,
                ]
            ),
            0
        );
        assert_eq!(
            fixture.state.last_error(0),
            ERROR_WINHTTP_INCORRECT_HANDLE_STATE
        );
    }

    #[test]
    fn query_headers_date_output_invalid_memory_is_a_memory_fault() {
        let (port, _, server) = serve_once(
            b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nDate: Sun, 06 Nov 1994 08:49:37 GMT\r\n\r\n",
        );
        let mut fixture = Fixture::new();
        let request = open_loopback_request(&mut fixture, port);
        assert_eq!(
            fixture.call("WinHttpSendRequest", &[request, 0, 0, 0, 0, 0, 0]),
            1
        );
        assert_eq!(fixture.call("WinHttpReceiveResponse", &[request, 0]), 1);
        server.join().unwrap();
        fixture.memory.write_u32(0x2908, 128).unwrap();

        for (level, output, length_ptr) in [
            (
                WINHTTP_QUERY_DATE | WINHTTP_QUERY_FLAG_SYSTEMTIME,
                0x9000,
                0x2908,
            ),
            (
                WINHTTP_QUERY_DATE | WINHTTP_QUERY_FLAG_SYSTEMTIME,
                0x2a00,
                0x9000,
            ),
            (WINHTTP_QUERY_DATE, 0x9000, 0x2908),
        ] {
            fixture.memory.write_u32(0x2908, 128).unwrap();
            let mut cpu = CpuState::default();
            cpu.set(Register::Rcx, request);
            cpu.set(Register::Rdx, u64::from(level));
            cpu.set(Register::R9, output);
            cpu.set(Register::Rsp, 0x7000);
            fixture.memory.write_u64(0x7028, length_ptr).unwrap();
            fixture.memory.write_u64(0x7030, 0).unwrap();
            let descriptor = fixture
                .registry
                .resolve(MODULE, &ImportName::Name("WinHttpQueryHeaders".to_owned()))
                .unwrap();
            let result = (descriptor.handler)(&Win64Args::new(&cpu), &mut cpu, &mut fixture.memory);
            assert!(
                matches!(result, Err(ExitReason::MemoryFault(_))),
                "{result:?}"
            );
        }
    }

    #[test]
    fn write_data_streams_the_declared_body_before_receiving() {
        let (port, captured, server) = serve_once(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n");
        let mut fixture = Fixture::new();
        write_wide(&mut fixture.memory, 0x2200, "POST");
        let request = open_loopback_request(&mut fixture, port);
        fixture.memory.write_bytes(0x3100, b"0123").unwrap();
        fixture.memory.write_bytes(0x3200, b"456").unwrap();
        fixture.memory.write_bytes(0x3300, b"789A").unwrap();
        assert_eq!(
            fixture.call("WinHttpSendRequest", &[request, 0, 0, 0x3100, 4, 11, 0]),
            1
        );
        assert_eq!(fixture.call("WinHttpReceiveResponse", &[request, 0]), 0);
        assert_eq!(
            fixture.state.last_error(0),
            ERROR_WINHTTP_INCORRECT_HANDLE_STATE
        );

        fixture.memory.write_u32(0x3400, 99).unwrap();
        assert_eq!(
            fixture.call("WinHttpWriteData", &[request, 0, 0, 0x3400]),
            1
        );
        assert_eq!(fixture.memory.read_u32(0x3400).unwrap(), 0);
        assert_eq!(fixture.call("WinHttpReceiveResponse", &[request, 0]), 0);
        assert_eq!(
            fixture.state.last_error(0),
            ERROR_WINHTTP_INCORRECT_HANDLE_STATE
        );

        for (address, length) in [(0x3200, 3), (0x3300, 4)] {
            fixture.memory.write_u32(0x3400, 99).unwrap();
            assert_eq!(
                fixture.call("WinHttpWriteData", &[request, address, length, 0x3400]),
                1
            );
            assert_eq!(u64::from(fixture.memory.read_u32(0x3400).unwrap()), length);
        }
        assert_eq!(fixture.call("WinHttpReceiveResponse", &[request, 0]), 1);
        server.join().unwrap();
        let captured = captured.lock().unwrap();
        let request_text = String::from_utf8_lossy(&captured);
        assert!(
            request_text.contains("Content-Length: 11\r\n"),
            "{request_text}"
        );
        assert!(request_text.ends_with("0123456789A"), "{request_text}");
    }

    #[test]
    fn write_data_rejects_bad_state_memory_and_lengths_without_consuming_budget() {
        let (port, _captured, server) = serve_once(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n");
        let mut fixture = Fixture::new();
        write_wide(&mut fixture.memory, 0x2200, "POST");
        let request = open_loopback_request(&mut fixture, port);
        assert_eq!(
            fixture.call("WinHttpWriteData", &[request, 0x3200, 1, 0x3400]),
            0
        );
        assert_eq!(
            fixture.state.last_error(0),
            ERROR_WINHTTP_INCORRECT_HANDLE_STATE
        );
        fixture.memory.write_bytes(0x3200, b"abcd").unwrap();
        assert_eq!(
            fixture.call("WinHttpSendRequest", &[request, 0, 0, 0x3200, 1, 4, 0]),
            1
        );

        fixture.memory.write_u32(0x3400, 99).unwrap();
        for (args, error) in [
            ([request, 0x3200, 4, 0x3400], ERROR_INVALID_PARAMETER),
            ([request, 0x9000, 1, 0x3400], ERROR_INVALID_PARAMETER),
            ([request, 0x3200, 1, 0], ERROR_INVALID_PARAMETER),
            (
                [
                    request,
                    0x3200,
                    u64::from(MAX_OPTIONAL_BODY_BYTES) + 1,
                    0x3400,
                ],
                ERROR_OUTOFMEMORY,
            ),
        ] {
            assert_eq!(fixture.call("WinHttpWriteData", &args), 0, "{args:?}");
            assert_eq!(fixture.state.last_error(0), error);
        }
        assert_eq!(fixture.memory.read_u32(0x3400).unwrap(), 0);
        assert_eq!(
            fixture.call("WinHttpWriteData", &[9999, 0x3200, 1, 0x3400]),
            0
        );
        assert_eq!(fixture.state.last_error(0), ERROR_INVALID_HANDLE);

        fixture.memory.write_bytes(0x3300, b"bcd").unwrap();
        assert_eq!(
            fixture.call("WinHttpWriteData", &[request, 0x3300, 3, 0x3400]),
            1
        );
        assert_eq!(fixture.call("WinHttpReceiveResponse", &[request, 0]), 1);
        assert_eq!(
            fixture.call("WinHttpWriteData", &[request, 0x3300, 1, 0x3400]),
            0
        );
        assert_eq!(
            fixture.state.last_error(0),
            ERROR_WINHTTP_INCORRECT_HANDLE_STATE
        );
        server.join().unwrap();
    }

    #[test]
    fn plaintext_secure_requests_are_refused_before_transport() {
        let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let mut fixture = Fixture::new();
        write_loopback_host(&mut fixture);
        let session = fixture.open_session();
        let connection = fixture.call("WinHttpConnect", &[session, 0x2100, port as u64, 0]);
        let request = fixture.call(
            "WinHttpOpenRequest",
            &[connection, 0, 0, 0, 0, 0, WINHTTP_FLAG_SECURE as u64],
        );
        assert_ne!(request, 0);
        assert_eq!(
            fixture.call("WinHttpSendRequest", &[request, 0, 0, 0, 0, 0, 0]),
            0
        );
        assert_eq!(fixture.state.last_error(0), ERROR_WINHTTP_CANNOT_CONNECT);
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
        assert_eq!(fixture.call("WinHttpReceiveResponse", &[request, 0]), 0);
        assert_eq!(
            fixture.state.last_error(0),
            ERROR_WINHTTP_INCORRECT_HANDLE_STATE
        );
        for (handle, expected) in [
            (request, ERROR_WINHTTP_CANNOT_CONNECT),
            (session, ERROR_WINHTTP_INCORRECT_HANDLE_TYPE),
            (0, ERROR_INVALID_HANDLE),
        ] {
            let descriptor = fixture
                .registry
                .resolve(MODULE, &ImportName::Name("WinHttpSendRequest".to_owned()))
                .unwrap();
            let args = Win64Args {
                rcx: handle,
                rdx: 0x9000,
                r8: 4,
                r9: 0,
                rsp: 0x9000,
            };
            assert_eq!(
                (descriptor.handler)(&args, &mut CpuState::default(), &mut fixture.memory),
                Ok(0)
            );
            assert_eq!(fixture.state.last_error(0), expected);
        }
    }

    #[test]
    fn concurrent_creation_is_allowed_on_the_same_parent_handles() {
        use std::sync::{Arc, Barrier};

        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let mut fixture = Fixture {
            registry: ImportRegistry::new(),
            state: Arc::clone(&state),
            memory: GuestMemory::new(),
        };
        register(&mut fixture.registry, &fixture.state);
        fixture
            .memory
            .map_region(0x1000, 0x8000, MemoryPermissions::READ_WRITE)
            .unwrap();
        write_wide(&mut fixture.memory, 0x2000, "agent");
        write_wide(&mut fixture.memory, 0x2100, "example.test");
        let session = fixture.open_session();
        let connection = fixture.call("WinHttpConnect", &[session, 0x2100, 80, 0]);
        assert_ne!(session, 0);
        assert_ne!(connection, 0);

        let barrier = Arc::new(Barrier::new(8));
        let mut threads = Vec::new();
        for use_connection in [false, true] {
            for _ in 0..4 {
                let state = Arc::clone(&state);
                let barrier = Arc::clone(&barrier);
                threads.push(std::thread::spawn(move || {
                    let mut registry = ImportRegistry::new();
                    register(&mut registry, &state);
                    let mut memory = GuestMemory::new();
                    memory
                        .map_region(0x1000, 0x8000, MemoryPermissions::READ_WRITE)
                        .unwrap();
                    write_wide(&mut memory, 0x2100, "example.test");
                    barrier.wait();
                    let parent = if use_connection { connection } else { session };
                    let symbol = if use_connection {
                        "WinHttpOpenRequest"
                    } else {
                        "WinHttpConnect"
                    };
                    let arguments = if use_connection {
                        [parent, 0, 0, 0, 0, 0, 0]
                    } else {
                        [parent, 0x2100, 80, 0, 0, 0, 0]
                    };
                    let handle = call_import(&mut registry, &mut memory, symbol, &arguments);
                    assert_ne!(handle, 0);
                }));
            }
        }
        for thread in threads {
            thread.join().unwrap();
        }
        assert_eq!(state.open_handle_count(), 10);
    }

    #[test]
    fn concurrent_services_share_one_thread_safe_handle_table() {
        use std::sync::{Arc, Barrier};

        let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
        let barrier = Arc::new(Barrier::new(4));
        let mut threads = Vec::new();
        for _ in 0..4 {
            let state = Arc::clone(&state);
            let barrier = Arc::clone(&barrier);
            threads.push(std::thread::spawn(move || {
                let mut fixture = Fixture {
                    registry: ImportRegistry::new(),
                    state,
                    memory: GuestMemory::new(),
                };
                register(&mut fixture.registry, &fixture.state);
                fixture
                    .memory
                    .map_region(0x1000, 0x8000, MemoryPermissions::READ_WRITE)
                    .unwrap();
                write_wide(&mut fixture.memory, 0x2000, "agent");
                write_wide(&mut fixture.memory, 0x2100, "example.test");
                barrier.wait();
                let session = fixture.open_session();
                let connection = fixture.call("WinHttpConnect", &[session, 0x2100, 80, 0]);
                assert_ne!(session, 0);
                assert_ne!(connection, 0);
            }));
        }
        for thread in threads {
            thread.join().unwrap();
        }
        assert_eq!(state.open_handle_count(), 8);
        let handles = state.winhttp.lock().unwrap();
        assert_eq!(handles.open_count(), 8);
    }

    #[test]
    fn http_time_to_system_time_parses_all_three_documented_forms() {
        let mut fixture = Fixture::new();
        for (text, expected) in [
            (
                "Sun, 06 Nov 1994 08:49:37 GMT",
                [1994, 11, 0, 6, 8, 49, 37, 0],
            ),
            (
                "Sunday, 06-Nov-94 08:49:37 GMT",
                [1994, 11, 0, 6, 8, 49, 37, 0],
            ),
            ("Sun Nov  6 08:49:37 1994", [1994, 11, 0, 6, 8, 49, 37, 0]),
            ("Sun Nov 06 08:49:37 1994", [1994, 11, 0, 6, 8, 49, 37, 0]),
            (
                "Mon, 06 Nov 1994 08:49:37 GMT",
                [1994, 11, 0, 6, 8, 49, 37, 0],
            ),
            (
                "Thu, 29 Feb 2024 00:00:00 GMT",
                [2024, 2, 4, 29, 0, 0, 0, 0],
            ),
        ] {
            write_wide(&mut fixture.memory, 0x5000, text);
            fixture.memory.write_bytes(0x5100, &[0xaa; 16]).unwrap();
            assert_eq!(
                fixture.call("WinHttpTimeToSystemTime", &[0x5000, 0x5100]),
                1,
                "{text}"
            );
            assert_eq!(read_test_system_time(&fixture.memory, 0x5100), expected);
        }
    }

    #[test]
    fn http_time_to_system_time_rolls_the_rfc850_year_window() {
        let mut fixture = Fixture::new();
        for (text, year) in [
            ("Sunday, 06-Nov-76 08:49:37 GMT", 2076),
            ("Sunday, 06-Nov-77 08:49:37 GMT", 1977),
        ] {
            write_wide(&mut fixture.memory, 0x5000, text);
            assert_eq!(
                fixture.call("WinHttpTimeToSystemTime", &[0x5000, 0x5100]),
                1,
                "{text}"
            );
            assert_eq!(read_test_system_time(&fixture.memory, 0x5100)[0], year);
        }
    }

    #[test]
    fn http_time_to_system_time_rejects_malformed_dates_and_bad_memory() {
        let mut fixture = Fixture::new();
        for text in [
            "Sun, 06 Nov 1994 08:49:37 UTC",
            "sun, 06 Nov 1994 08:49:37 GMT",
            "Sun, 29 Feb 2023 08:49:37 GMT",
            "Sun, 06 Nov 1994 24:00:00 GMT",
            "Sun Nov 6 08:49:37 1994",
            "Sunday, 06-Nov-1994 08:49:37 GMT",
            "",
        ] {
            write_wide(&mut fixture.memory, 0x5000, text);
            fixture.memory.write_bytes(0x5100, &[0xaa; 16]).unwrap();
            assert_eq!(
                fixture.call("WinHttpTimeToSystemTime", &[0x5000, 0x5100]),
                0,
                "{text}"
            );
            assert_eq!(read_test_system_time(&fixture.memory, 0x5100), [0xaaaa; 8]);
            assert_eq!(fixture.state.last_error(0), ERROR_INVALID_PARAMETER);
        }
        assert_eq!(fixture.call("WinHttpTimeToSystemTime", &[0, 0x5100]), 0);
        assert_eq!(fixture.call("WinHttpTimeToSystemTime", &[0x5000, 0]), 0);
        assert_eq!(
            fixture.call("WinHttpTimeToSystemTime", &[0x5000, 0x9000]),
            0
        );
    }

    #[test]
    fn http_time_from_system_time_formats_rfc1123_and_round_trips() {
        let mut fixture = Fixture::new();
        // The input weekday is deliberately wrong: the calendar date determines it.
        write_test_system_time(
            &mut fixture.memory,
            0x5100,
            [1994, 11, 6, 6, 8, 49, 37, 123],
        );
        assert_eq!(
            fixture.call("WinHttpTimeFromSystemTime", &[0x5100, 0x5000]),
            1
        );
        assert_eq!(
            read_test_wide(&fixture.memory, 0x5000, 58),
            "Sun, 06 Nov 1994 08:49:37 GMT"
        );
        assert_eq!(fixture.memory.read_u16(0x5000 + 58).unwrap(), 0);

        assert_eq!(
            fixture.call("WinHttpTimeToSystemTime", &[0x5000, 0x5200]),
            1
        );
        assert_eq!(
            read_test_system_time(&fixture.memory, 0x5200),
            [1994, 11, 0, 6, 8, 49, 37, 0]
        );
    }

    #[test]
    fn http_time_from_system_time_rejects_invalid_times_and_bad_memory() {
        let mut fixture = Fixture::new();
        for fields in [
            [2023, 2, 0, 29, 8, 49, 37, 0],
            [1994, 11, 0, 6, 24, 0, 0, 0],
            [1994, 11, 0, 6, 8, 60, 0, 0],
            [1994, 11, 0, 6, 8, 0, 60, 0],
            [1994, 11, 0, 6, 8, 0, 0, 1000],
            [0, 11, 0, 6, 8, 0, 0, 0],
        ] {
            write_test_system_time(&mut fixture.memory, 0x5100, fields);
            assert_eq!(
                fixture.call("WinHttpTimeFromSystemTime", &[0x5100, 0x5000]),
                0,
                "{fields:?}"
            );
            assert_eq!(fixture.state.last_error(0), ERROR_INVALID_PARAMETER);
        }
        assert_eq!(fixture.call("WinHttpTimeFromSystemTime", &[0, 0x5000]), 0);
        assert_eq!(fixture.call("WinHttpTimeFromSystemTime", &[0x5100, 0]), 0);
        assert_eq!(
            fixture.call("WinHttpTimeFromSystemTime", &[0x5100, 0x9000]),
            0
        );
    }
}
