// SPDX-License-Identifier: GPL-3.0-or-later
//! Focused public-contract regressions retained from the #535 integration.
mod support;
use support::*;
use xenora_loader::cpu::ExitReason;
use xenora_loader::memory::MemoryPermissions;

#[test]
fn strncat_short_source_fits_without_count_padding() {
    let mut guest = Guest::new(&[("ucrtbase.dll", "strncat")], &[]);
    let dest = 0x60_000;
    guest
        .memory
        .map_region(dest, 3, MemoryPermissions::READ_WRITE)
        .unwrap();
    guest.memory.write_bytes(dest, b"x\0!").unwrap();
    guest.memory.write_bytes(SCRATCH, b"y\0").unwrap();
    assert_eq!(guest.call("strncat", &[dest, SCRATCH, 4]), dest);
    let mut bytes = [0; 3];
    guest.memory.read_bytes(dest, &mut bytes).unwrap();
    assert_eq!(&bytes, b"xy\0");
    assert_eq!(guest.call("strncat", &[dest, 0, 0]), dest);
}

#[test]
fn aligned_pair_preserves_distinct_live_storage_and_matching_release() {
    for imports in [
        &[
            ("ucrtbase.dll", "_aligned_malloc"),
            ("ucrtbase.dll", "_aligned_free"),
            ("ucrtbase.dll", "_errno"),
        ],
        &[
            ("api-ms-win-crt-heap-l1-1-0.dll", "_aligned_malloc"),
            ("api-ms-win-crt-heap-l1-1-0.dll", "_aligned_free"),
            ("ucrtbase.dll", "_errno"),
        ],
    ] {
        let mut guest = Guest::new(imports, &[]);
        let mut blocks = Vec::new();
        for (index, alignment) in [1, 16, 4096, 65536].into_iter().enumerate() {
            let block = guest.call("_aligned_malloc", &[40, alignment]);
            assert_ne!(block, 0);
            assert_eq!(block % alignment, 0);
            assert!(!blocks.contains(&block));
            guest.memory.write_u8(block, index as u8 + 1).unwrap();
            blocks.push(block);
        }
        for (index, block) in blocks.into_iter().enumerate() {
            assert_eq!(guest.memory.read_u8(block).unwrap(), index as u8 + 1);
            guest.call("_aligned_free", &[block]);
            assert!(matches!(
                guest.fails("_aligned_free", &[block]),
                ExitReason::MemoryFault(_)
            ));
        }
        let errno = guest.call("_errno", &[]);
        for (size, alignment) in [(0, 16), (16, 0), (16, 3)] {
            assert_eq!(guest.call("_aligned_malloc", &[size, alignment]), 0);
            assert_eq!(guest.u32_at(errno), 22);
        }
        assert_eq!(guest.call("_aligned_malloc", &[u64::MAX, 16]), 0);
        assert_eq!(guest.u32_at(errno), 12);
        guest.call("_aligned_free", &[0]);
        assert_eq!(guest.u32_at(errno), 12);
    }
}

const SOCKETS: &[(&str, &str)] = &[
    ("ws2_32.dll", "WSAStartup"),
    ("ws2_32.dll", "socket"),
    ("ws2_32.dll", "bind"),
    ("ws2_32.dll", "listen"),
    ("ws2_32.dll", "connect"),
    ("ws2_32.dll", "accept"),
    ("ws2_32.dll", "shutdown"),
    ("ws2_32.dll", "send"),
    ("ws2_32.dll", "recv"),
    ("ws2_32.dll", "getsockopt"),
];
fn connected() -> (Guest, u64, u64) {
    let mut guest = Guest::new(SOCKETS, &[]);
    assert_eq!(guest.call("WSAStartup", &[0x202, SCRATCH]), 0);
    let listener = guest.call("socket", &[2, 1, 6]);
    let client = guest.call("socket", &[2, 1, 6]);
    guest
        .memory
        .write_bytes(
            SCRATCH,
            &[2, 0, 0x1f, 0x90, 127, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0],
        )
        .unwrap();
    assert_eq!(guest.call("bind", &[listener, SCRATCH, 16]), 0);
    assert_eq!(guest.call("listen", &[listener, 4]), 0);
    assert_eq!(guest.call("connect", &[client, SCRATCH, 16]), 0);
    let server = guest.call("accept", &[listener, 0, 0]);
    assert_ne!(server, u64::MAX);
    (guest, client, server)
}
#[test]
fn tcp_half_close_drains_data_then_eof_and_keeps_reverse_direction() {
    let (mut guest, client, server) = connected();
    guest.memory.write_bytes(SCRATCH, b"ping").unwrap();
    assert_eq!(guest.call("send", &[client, SCRATCH, 4, 0]), 4);
    assert_eq!(guest.call("shutdown", &[client, 1]), 0);
    assert_eq!(guest.call("recv", &[server, SCRATCH + 32, 4, 0]), 4);
    assert_eq!(guest.call("recv", &[server, SCRATCH + 32, 4, 0]), 0);
    assert_eq!(guest.call("send", &[server, SCRATCH, 4, 0]), 4);
    assert_eq!(guest.call("recv", &[client, SCRATCH + 32, 4, 0]), 4);
    assert_eq!(
        guest.call("send", &[client, SCRATCH, 4, 0]),
        u32::MAX as u64
    );
}
#[test]
fn accepted_tcp_socket_reports_stream_type() {
    let (mut guest, client, server) = connected();
    let udp = guest.call("socket", &[2, 2, 17]);
    for (socket, expected) in [(client, 1), (server, 1), (udp, 2)] {
        guest.memory.write_u32(SCRATCH + 40, 4).unwrap();
        assert_eq!(
            guest.call(
                "getsockopt",
                &[socket, 0xffff, 0x1008, SCRATCH + 32, SCRATCH + 40]
            ),
            0
        );
        assert_eq!(guest.u32_at(SCRATCH + 32), expected);
    }
}

#[test]
fn tcp_half_close_and_type_through_ordinal_iat() {
    use std::sync::Arc;
    use xenora_loader::cpu::{CpuState, Register};
    use xenora_loader::dbt::DbtEngine;
    use xenora_loader::imports::ImportRegistry;
    use xenora_loader::pe::ParsedPe;
    use xenora_loader::services::{MockClock, ServicesState, register_standard_services};

    // Public Winsock ordinals in the same order as SOCKETS above.
    let ordinals = [115, 23, 2, 13, 4, 1, 22, 19, 16, 7];
    let imports: Vec<_> = ordinals
        .iter()
        .map(|ordinal| ("ws2_32.dll", *ordinal))
        .collect();
    let (bytes, _) = build_ordinal_image(&imports);
    let pe = ParsedPe::parse(&bytes).unwrap();
    let mut memory = pe.load_into_memory(&bytes).unwrap().memory;
    memory
        .map_region(SCRATCH, SCRATCH_LEN as usize, MemoryPermissions::READ_WRITE)
        .unwrap();
    memory
        .map_region(STACK, 0x1000, MemoryPermissions::READ_WRITE)
        .unwrap();
    let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    let mut registry = ImportRegistry::new();
    register_standard_services(&mut registry, state);
    assert_eq!(
        registry
            .bind_imports(&pe, &bytes, BASE, &mut memory)
            .unwrap(),
        SOCKETS.len()
    );
    let mut engine = DbtEngine::new(256 * 1024).unwrap();
    engine.set_import_registry(registry);
    let mut call = |memory: &mut xenora_loader::memory::GuestMemory, ordinal: u16, args: &[u64]| {
        let index = ordinals.iter().position(|value| *value == ordinal).unwrap() as u64;
        let mut cpu = CpuState::new(BASE + u64::from(CODE_RVA) + 16 * index, STACK_TOP);
        for (register, &value) in [Register::Rcx, Register::Rdx, Register::R8, Register::R9]
            .into_iter()
            .zip(args)
        {
            cpu.set(register, value);
        }
        for (index, value) in args.iter().skip(4).enumerate() {
            memory
                .write_u64(STACK_TOP + 32 + 8 * index as u64, *value)
                .unwrap();
        }
        let result = engine.run(&mut cpu, memory, 8);
        assert_eq!(result.exit_reason, ExitReason::Halt, "ordinal {ordinal}");
        cpu.get(Register::Rax)
    };
    assert_eq!(call(&mut memory, 115, &[0x202, SCRATCH]), 0);
    let listener = call(&mut memory, 23, &[2, 1, 6]);
    let client = call(&mut memory, 23, &[2, 1, 6]);
    memory
        .write_bytes(
            SCRATCH,
            &[2, 0, 0x1f, 0x90, 127, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0],
        )
        .unwrap();
    assert_eq!(call(&mut memory, 2, &[listener, SCRATCH, 16]), 0);
    assert_eq!(call(&mut memory, 13, &[listener, 4]), 0);
    assert_eq!(call(&mut memory, 4, &[client, SCRATCH, 16]), 0);
    let server = call(&mut memory, 1, &[listener, 0, 0]);
    assert_ne!(server, u64::MAX);
    memory.write_u32(SCRATCH + 40, 4).unwrap();
    assert_eq!(
        call(
            &mut memory,
            7,
            &[server, 0xffff, 0x1008, SCRATCH + 32, SCRATCH + 40]
        ),
        0
    );
    assert_eq!(memory.read_u32(SCRATCH + 32).unwrap(), 1);
    memory.write_bytes(SCRATCH, b"ping").unwrap();
    assert_eq!(call(&mut memory, 19, &[client, SCRATCH, 4, 0]), 4);
    assert_eq!(call(&mut memory, 22, &[client, 1]), 0);
    assert_eq!(call(&mut memory, 16, &[server, SCRATCH + 32, 4, 0]), 4);
    assert_eq!(call(&mut memory, 16, &[server, SCRATCH + 32, 4, 0]), 0);
    assert_eq!(call(&mut memory, 19, &[server, SCRATCH, 4, 0]), 4);
    assert_eq!(call(&mut memory, 16, &[client, SCRATCH + 32, 4, 0]), 4);
}
