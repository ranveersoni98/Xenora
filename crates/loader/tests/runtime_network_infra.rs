// SPDX-License-Identifier: GPL-3.0-or-later

mod support;
use support::{Guest, SCRATCH};

const IMPORTS: &[(&str, &str)] = &[
    ("ws2_32.dll", "GetAddrInfoW"),
    ("ws2_32.dll", "FreeAddrInfoW"),
    ("ws2_32.dll", "GetNameInfoW"),
    ("iphlpapi.dll", "GetAdaptersAddresses"),
    ("iphlpapi.dll", "ConvertInterfaceIndexToLuid"),
    ("iphlpapi.dll", "ConvertInterfaceLuidToGuid"),
    ("iphlpapi.dll", "ConvertInterfaceLuidToIndex"),
    ("iphlpapi.dll", "ConvertInterfaceGuidToLuid"),
    ("iphlpapi.dll", "ConvertInterfaceLuidToAlias"),
    ("iphlpapi.dll", "ConvertInterfaceAliasToLuid"),
    ("iphlpapi.dll", "ConvertInterfaceLuidToNameW"),
    ("iphlpapi.dll", "ConvertInterfaceLuidToNameA"),
    ("iphlpapi.dll", "ConvertInterfaceNameToLuidW"),
    ("iphlpapi.dll", "ConvertInterfaceNameToLuidA"),
    ("iphlpapi.dll", "ConvertLengthToIpv4Mask"),
    ("iphlpapi.dll", "ConvertIpv4MaskToLength"),
    ("iphlpapi.dll", "if_indextoname"),
    ("iphlpapi.dll", "if_nametoindex"),
    ("iphlpapi.dll", "GetExtendedUdpTable"),
    ("iphlpapi.dll", "FreeMibTable"),
    ("iphlpapi.dll", "GetIpNetTable"),
    ("iphlpapi.dll", "GetIpAddrTable"),
    ("iphlpapi.dll", "InitializeUnicastIpAddressEntry"),
    ("iphlpapi.dll", "GetAdapterIndex"),
    ("iphlpapi.dll", "GetFriendlyIfIndex"),
    ("iphlpapi.dll", "GetNumberOfInterfaces"),
    ("iphlpapi.dll", "GetBestInterface"),
    ("iphlpapi.dll", "GetBestInterfaceEx"),
    ("iphlpapi.dll", "GetIfTable"),
    ("iphlpapi.dll", "GetIfEntry"),
    ("ntdll.dll", "RtlEthernetAddressToStringA"),
    ("ntdll.dll", "RtlEthernetAddressToStringW"),
    ("ntdll.dll", "RtlEthernetStringToAddressA"),
    ("ntdll.dll", "RtlEthernetStringToAddressW"),
    ("ntdll.dll", "RtlIpv4AddressToStringA"),
    ("ntdll.dll", "RtlIpv4AddressToStringExA"),
    ("ntdll.dll", "RtlIpv4AddressToStringW"),
    ("ntdll.dll", "RtlIpv4AddressToStringExW"),
    ("ntdll.dll", "RtlIpv4StringToAddressA"),
    ("ntdll.dll", "RtlIpv4StringToAddressExA"),
    ("ntdll.dll", "RtlIpv4StringToAddressW"),
    ("ntdll.dll", "RtlIpv4StringToAddressExW"),
    ("ntdll.dll", "RtlIpv6AddressToStringA"),
    ("ntdll.dll", "RtlIpv6AddressToStringExA"),
    ("ntdll.dll", "RtlIpv6AddressToStringW"),
    ("ntdll.dll", "RtlIpv6AddressToStringExW"),
    ("ntdll.dll", "RtlIpv6StringToAddressA"),
    ("ntdll.dll", "RtlIpv6StringToAddressExA"),
    ("ntdll.dll", "RtlIpv6StringToAddressExW"),
    ("ntdll.dll", "RtlIpv6StringToAddressW"),
];
const OUT: u64 = SCRATCH;
const TEXT: u64 = SCRATCH + 0x100;
fn wide(guest: &mut Guest, address: u64, text: &str) {
    for (i, u) in text.encode_utf16().chain([0]).enumerate() {
        guest.memory.write_u16(address + 2 * i as u64, u).unwrap();
    }
}
fn read_wide(guest: &Guest, address: u64) -> String {
    let mut u = Vec::new();
    for i in 0..64 {
        let x = guest.u16_at(address + 2 * i);
        if x == 0 {
            break;
        }
        u.push(x)
    }
    String::from_utf16(&u).unwrap()
}

fn narrow(guest: &mut Guest, address: u64, text: &str) {
    guest.memory.write_bytes(address, text.as_bytes()).unwrap();
    guest
        .memory
        .write_u8(address + text.len() as u64, 0)
        .unwrap();
}
fn read_narrow(guest: &Guest, address: u64) -> String {
    let mut bytes = Vec::new();
    for i in 0..64 {
        let byte = guest.memory.read_u8(address + i).unwrap();
        if byte == 0 {
            break;
        }
        bytes.push(byte);
    }
    String::from_utf8(bytes).unwrap()
}

#[test]
fn network_ipv4_conversion_addrinfo_and_tables_are_serialized() {
    let mut g = Guest::new(IMPORTS, &[]);
    // Strict IPv4 parse plus textual formatting round trip.
    wide(&mut g, TEXT, "127.0.0.1:443");
    assert_eq!(
        g.call("RtlIpv4StringToAddressExW", &[TEXT, 1, OUT, OUT + 8]),
        0
    );
    assert_eq!(g.u16_at(OUT + 8), 443u16.to_be());
    let end = g.call("RtlIpv4AddressToStringW", &[OUT, TEXT + 0x40]);
    assert_ne!(end, 0);
    assert_eq!(read_wide(&g, TEXT + 0x40), "127.0.0.1");
    g.memory.write_u32(OUT + 0x4c, 32).unwrap();
    assert_eq!(
        g.call(
            "RtlIpv4AddressToStringExW",
            &[OUT, u64::from(443u16.to_be()), TEXT + 0x40, OUT + 0x4c]
        ),
        0
    );
    assert_eq!(read_wide(&g, TEXT + 0x40), "127.0.0.1:443");
    assert_eq!(g.u32_at(OUT + 0x4c), 14);
    g.memory.write_u32(OUT + 0x4c, 5).unwrap();
    assert_eq!(
        g.call(
            "RtlIpv4AddressToStringExW",
            &[OUT, u64::from(443u16.to_be()), TEXT + 0x40, OUT + 0x4c]
        ),
        0xC000_000D
    );
    assert_eq!(g.u32_at(OUT + 0x4c), 14);
    wide(&mut g, TEXT, "127.00.0.1:443");
    assert_eq!(
        g.call("RtlIpv4StringToAddressExW", &[TEXT, 1, OUT, OUT + 8]),
        0xC000_000D
    );
    wide(&mut g, TEXT, "127.0.0.1:443");

    // The non-Ex IPv4 parser reports the first unconverted character and accepts
    // legacy radix and shortened forms when strict mode is disabled.
    wide(&mut g, TEXT, "1.1.1.0xff");
    assert_eq!(
        g.call("RtlIpv4StringToAddressW", &[TEXT, 0, OUT + 0x50, OUT]),
        0
    );
    assert_eq!(g.u64_at(OUT + 0x50), TEXT + 20);
    assert_eq!(g.memory.read_u8(OUT).unwrap(), 1);
    assert_eq!(g.memory.read_u8(OUT + 3).unwrap(), 255);
    wide(&mut g, TEXT, "017700000001");
    assert_eq!(
        g.call("RtlIpv4StringToAddressW", &[TEXT, 0, OUT + 0x50, OUT]),
        0
    );
    assert_eq!(g.u64_at(OUT + 0x50), TEXT + 24);
    assert_eq!(g.memory.read_u8(OUT).unwrap(), 127);
    assert_eq!(g.memory.read_u8(OUT + 3).unwrap(), 1);
    wide(&mut g, TEXT, "203569230");
    assert_eq!(
        g.call("RtlIpv4StringToAddressW", &[TEXT, 0, OUT + 0x50, OUT]),
        0
    );
    assert_eq!(g.memory.read_u8(OUT).unwrap(), 12);
    assert_eq!(g.memory.read_u8(OUT + 1).unwrap(), 34);
    assert_eq!(g.memory.read_u8(OUT + 2).unwrap(), 56);
    assert_eq!(g.memory.read_u8(OUT + 3).unwrap(), 78);
    wide(&mut g, TEXT, "1.223756");
    assert_eq!(
        g.call("RtlIpv4StringToAddressW", &[TEXT, 0, OUT + 0x50, OUT]),
        0
    );
    assert_eq!(g.memory.read_u8(OUT).unwrap(), 1);
    assert_eq!(g.memory.read_u8(OUT + 1).unwrap(), 3);
    assert_eq!(g.memory.read_u8(OUT + 2).unwrap(), 106);
    assert_eq!(g.memory.read_u8(OUT + 3).unwrap(), 12);
    wide(&mut g, TEXT, "3.4.756");
    assert_eq!(
        g.call("RtlIpv4StringToAddressW", &[TEXT, 0, OUT + 0x50, OUT]),
        0
    );
    assert_eq!(g.memory.read_u8(OUT + 2).unwrap(), 2);
    assert_eq!(g.memory.read_u8(OUT + 3).unwrap(), 244);
    wide(&mut g, TEXT, "3.4.5.6 trailing");
    assert_eq!(
        g.call("RtlIpv4StringToAddressW", &[TEXT, 1, OUT + 0x50, OUT]),
        0
    );
    assert_eq!(g.u64_at(OUT + 0x50), TEXT + 14);
    assert_eq!(g.memory.read_u8(OUT + 3).unwrap(), 6);
    wide(&mut g, TEXT, "1.1.1.010");
    assert_eq!(
        g.call("RtlIpv4StringToAddressW", &[TEXT, 1, OUT + 0x50, OUT]),
        0xC000_000D
    );

    // Ex accepts those documented shortened forms in non-strict mode, but
    // unlike the non-Ex entry point it rejects trailing non-port text.
    wide(&mut g, TEXT, "1.2.3");
    assert_eq!(
        g.call("RtlIpv4StringToAddressExW", &[TEXT, 0, OUT, OUT + 8]),
        0
    );
    assert_eq!(g.memory.read_u8(OUT).unwrap(), 1);
    assert_eq!(g.memory.read_u8(OUT + 1).unwrap(), 2);
    assert_eq!(g.memory.read_u8(OUT + 2).unwrap(), 0);
    assert_eq!(g.memory.read_u8(OUT + 3).unwrap(), 3);
    assert_eq!(g.u16_at(OUT + 8), 0);
    wide(&mut g, TEXT, "0x7f000001");
    assert_eq!(
        g.call("RtlIpv4StringToAddressExW", &[TEXT, 0, OUT, OUT + 8]),
        0
    );
    assert_eq!(g.memory.read_u8(OUT).unwrap(), 127);
    assert_eq!(g.memory.read_u8(OUT + 3).unwrap(), 1);
    wide(&mut g, TEXT, "3.4.5.6 trailing");
    assert_eq!(
        g.call("RtlIpv4StringToAddressExW", &[TEXT, 0, OUT, OUT + 8]),
        0xC000_000D
    );
    // ANSI IPv4 entry points use the same byte-oriented numeric grammar.
    let ansi = TEXT + 0x300;
    narrow(&mut g, ansi, "1.1.1.0xff");
    assert_eq!(
        g.call("RtlIpv4StringToAddressA", &[ansi, 0, OUT + 0x50, OUT]),
        0
    );
    assert_eq!(g.u64_at(OUT + 0x50), ansi + 10);
    assert_eq!(g.memory.read_u8(OUT).unwrap(), 1);
    assert_eq!(g.memory.read_u8(OUT + 3).unwrap(), 255);
    narrow(&mut g, ansi, "1.2.3:443");
    assert_eq!(
        g.call("RtlIpv4StringToAddressExA", &[ansi, 0, OUT, OUT + 8]),
        0
    );
    assert_eq!(g.memory.read_u8(OUT).unwrap(), 1);
    assert_eq!(g.memory.read_u8(OUT + 1).unwrap(), 2);
    assert_eq!(g.memory.read_u8(OUT + 2).unwrap(), 0);
    assert_eq!(g.memory.read_u8(OUT + 3).unwrap(), 3);
    assert_eq!(g.u16_at(OUT + 8), 443u16.to_be());
    let end_a = g.call("RtlIpv4AddressToStringA", &[OUT, ansi + 0x40]);
    assert_eq!(end_a, ansi + 0x40 + 7);
    assert_eq!(read_narrow(&g, ansi + 0x40), "1.2.0.3");
    g.memory.write_u32(OUT + 0x4c, 32).unwrap();
    assert_eq!(
        g.call(
            "RtlIpv4AddressToStringExA",
            &[OUT, u64::from(443u16.to_be()), ansi + 0x40, OUT + 0x4c]
        ),
        0
    );
    assert_eq!(read_narrow(&g, ansi + 0x40), "1.2.0.3:443");
    assert_eq!(g.u32_at(OUT + 0x4c), 12);

    wide(&mut g, TEXT, "127.0.0.1:443");

    // Ethernet conversion uses uppercase EUI-48 dash notation and prefix parsing.
    g.memory
        .write_bytes(OUT + 0x980, &[0xf4, 0xce, 0x46, 0x2d, 0x90, 0x8c])
        .unwrap();
    assert_eq!(
        g.call("RtlEthernetAddressToStringA", &[OUT + 0x980, OUT + 0xa0]),
        OUT + 0xa0 + 17
    );
    let mut formatted = [0u8; 18];
    g.memory.read_bytes(OUT + 0xa0, &mut formatted).unwrap();
    assert_eq!(&formatted, b"F4-CE-46-2D-90-8C\0");
    assert_eq!(
        g.call("RtlEthernetAddressToStringW", &[OUT + 0x980, OUT + 0xc0]),
        OUT + 0xc0 + 34
    );
    assert_eq!(read_wide(&g, OUT + 0xc0), "F4-CE-46-2D-90-8C");
    g.memory
        .write_bytes(TEXT, b"f4-ce-46-2d-90-8c trailing\0")
        .unwrap();
    assert_eq!(
        g.call(
            "RtlEthernetStringToAddressA",
            &[TEXT, OUT + 0x90, OUT + 0x980]
        ),
        0
    );
    let mut ethernet = [0u8; 6];
    g.memory.read_bytes(OUT + 0x980, &mut ethernet).unwrap();
    assert_eq!(ethernet, [0xf4, 0xce, 0x46, 0x2d, 0x90, 0x8c]);
    assert_eq!(g.u64_at(OUT + 0x90), TEXT + 17);
    wide(&mut g, TEXT, "F4-CE-46-2D-90-8C remainder");
    assert_eq!(
        g.call(
            "RtlEthernetStringToAddressW",
            &[TEXT, OUT + 0x90, OUT + 0x980]
        ),
        0
    );
    assert_eq!(g.u64_at(OUT + 0x90), TEXT + 34);
    wide(&mut g, TEXT, "F4:CE:46:2D:90:8C");
    assert_eq!(
        g.call(
            "RtlEthernetStringToAddressW",
            &[TEXT, OUT + 0x90, OUT + 0x980]
        ),
        0xC000_000D
    );
    assert_eq!(g.u64_at(OUT + 0x90), TEXT);

    // IPv6 compressed formatting and exact numeric parsing round trip.
    wide(&mut g, TEXT, "2001:0db8:0000:0000:0000:ff00:0042:8329");
    assert_eq!(
        g.call("RtlIpv6StringToAddressW", &[TEXT, OUT + 0x20, OUT + 0x30]),
        0
    );
    assert_eq!(g.u64_at(OUT + 0x20), TEXT + 78);
    let end6 = g.call("RtlIpv6AddressToStringW", &[OUT + 0x30, TEXT + 0x180]);
    assert_ne!(end6, 0);
    assert_eq!(read_wide(&g, TEXT + 0x180), "2001:db8::ff00:42:8329");
    // RFC 5952 mixed notation is used for compatible, mapped and ISATAP forms.
    let mut compatible = [0u8; 16];
    compatible[12..16].copy_from_slice(&[192, 0, 2, 1]);
    g.memory.write_bytes(OUT + 0x30, &compatible).unwrap();
    g.call("RtlIpv6AddressToStringW", &[OUT + 0x30, TEXT + 0x180]);
    assert_eq!(read_wide(&g, TEXT + 0x180), "::192.0.2.1");
    let mut isatap = [0u8; 16];
    isatap[..4].copy_from_slice(&[0x20, 0x01, 0x0d, 0xb8]);
    isatap[8..12].copy_from_slice(&[0, 0, 0x5e, 0xfe]);
    isatap[12..16].copy_from_slice(&[192, 168, 23, 3]);
    g.memory.write_bytes(OUT + 0x30, &isatap).unwrap();
    g.call("RtlIpv6AddressToStringW", &[OUT + 0x30, TEXT + 0x180]);
    assert_eq!(read_wide(&g, TEXT + 0x180), "2001:db8::5efe:192.168.23.3");
    wide(&mut g, TEXT, "2001:::1");
    assert_eq!(
        g.call("RtlIpv6StringToAddressW", &[TEXT, OUT + 0x20, OUT + 0x30]),
        0
    );
    assert_eq!(
        g.u64_at(OUT + 0x20),
        TEXT + 12,
        "terminates at the third colon"
    );
    wide(&mut g, TEXT, "not-ipv6");
    assert_eq!(
        g.call("RtlIpv6StringToAddressW", &[TEXT, OUT + 0x20, OUT + 0x30]),
        0xC000_000D
    );
    assert_eq!(g.u64_at(OUT + 0x20), TEXT);
    wide(&mut g, TEXT, "[fe80::1%7]:443");
    assert_eq!(
        g.call(
            "RtlIpv6StringToAddressExW",
            &[TEXT, OUT + 0x30, OUT + 0x40, OUT + 0x44]
        ),
        0
    );
    assert_eq!(g.memory.read_u8(OUT + 0x30).unwrap(), 0xfe);
    assert_eq!(g.memory.read_u8(OUT + 0x3f).unwrap(), 1);
    assert_eq!(g.u32_at(OUT + 0x40), 7u32.to_be());
    assert_eq!(g.u16_at(OUT + 0x44), 443u16.to_be());
    // Extended IPv6 formatting consumes network-order scope/port values and
    // reports character counts including the terminator.
    g.memory.write_u32(OUT + 0x48, 64).unwrap();
    assert_eq!(
        g.call(
            "RtlIpv6AddressToStringExW",
            &[
                OUT + 0x30,
                u64::from(g.u32_at(OUT + 0x40)),
                u64::from(g.u16_at(OUT + 0x44)),
                TEXT + 0x1c0,
                OUT + 0x48
            ]
        ),
        0
    );
    assert_eq!(read_wide(&g, TEXT + 0x1c0), "[fe80::1%7]:443");
    assert_eq!(g.u32_at(OUT + 0x48), 16);
    g.memory.write_u32(OUT + 0x48, 5).unwrap();
    assert_eq!(
        g.call(
            "RtlIpv6AddressToStringExW",
            &[
                OUT + 0x30,
                u64::from(g.u32_at(OUT + 0x40)),
                u64::from(g.u16_at(OUT + 0x44)),
                TEXT + 0x1c0,
                OUT + 0x48
            ]
        ),
        0xC000_000D
    );
    assert_eq!(g.u32_at(OUT + 0x48), 16);
    wide(&mut g, TEXT, "[fe80::1%eth0]:443");
    assert_eq!(
        g.call(
            "RtlIpv6StringToAddressExW",
            &[TEXT, OUT + 0x30, OUT + 0x40, OUT + 0x44]
        ),
        0xC000_000D
    );

    // ANSI IPv6 conversion uses byte terminators and the same network-order values.
    narrow(&mut g, ansi, "2001:db8::ff00:42:8329");
    assert_eq!(
        g.call("RtlIpv6StringToAddressA", &[ansi, OUT + 0x20, OUT + 0x30]),
        0
    );
    assert_eq!(g.u64_at(OUT + 0x20), ansi + 22);
    assert_eq!(g.memory.read_u8(OUT + 0x30).unwrap(), 0x20);
    assert_eq!(g.memory.read_u8(OUT + 0x31).unwrap(), 0x01);
    assert_eq!(g.memory.read_u8(OUT + 0x3f).unwrap(), 0x29);
    let end6a = g.call("RtlIpv6AddressToStringA", &[OUT + 0x30, ansi + 0x40]);
    assert_eq!(end6a, ansi + 0x40 + 22);
    assert_eq!(read_narrow(&g, ansi + 0x40), "2001:db8::ff00:42:8329");
    narrow(&mut g, ansi, "2001:::1");
    assert_eq!(
        g.call("RtlIpv6StringToAddressA", &[ansi, OUT + 0x20, OUT + 0x30]),
        0
    );
    assert_eq!(g.u64_at(OUT + 0x20), ansi + 6);
    narrow(&mut g, ansi, "[fe80::1%7]:443");
    assert_eq!(
        g.call(
            "RtlIpv6StringToAddressExA",
            &[ansi, OUT + 0x30, OUT + 0x40, OUT + 0x44]
        ),
        0
    );
    assert_eq!(g.memory.read_u8(OUT + 0x30).unwrap(), 0xfe);
    assert_eq!(g.memory.read_u8(OUT + 0x3f).unwrap(), 1);
    assert_eq!(g.u32_at(OUT + 0x40), 7u32.to_be());
    assert_eq!(g.u16_at(OUT + 0x44), 443u16.to_be());
    g.memory.write_u32(OUT + 0x48, 64).unwrap();
    assert_eq!(
        g.call(
            "RtlIpv6AddressToStringExA",
            &[
                OUT + 0x30,
                u64::from(g.u32_at(OUT + 0x40)),
                u64::from(g.u16_at(OUT + 0x44)),
                ansi + 0x40,
                OUT + 0x48
            ]
        ),
        0
    );
    assert_eq!(read_narrow(&g, ansi + 0x40), "[fe80::1%7]:443");
    assert_eq!(g.u32_at(OUT + 0x48), 16);
    // Numeric IPv6 getaddrinfo serializes AF_INET6 and sockaddr_in6.
    g.memory.write_bytes(OUT + 0x200, &[0; 48]).unwrap();
    g.memory.write_u32(OUT + 0x204, 23).unwrap();
    wide(&mut g, TEXT, "::1");
    wide(&mut g, TEXT + 0x20, "443");
    assert_eq!(
        g.call(
            "GetAddrInfoW",
            &[TEXT, TEXT + 0x20, OUT + 0x200, OUT + 0x10]
        ),
        0
    );
    let ai6 = g.u64_at(OUT + 0x10);
    assert_eq!(g.u32_at(ai6 + 4), 23);
    assert_eq!(g.u64_at(ai6 + 16), 28);
    let sa6 = g.u64_at(ai6 + 32);
    assert_eq!(g.u16_at(sa6), 23);
    assert_eq!(g.u16_at(sa6 + 2), 443u16.to_be());
    assert_eq!(g.memory.read_u8(sa6 + 23).unwrap(), 1);
    assert_eq!(
        g.call(
            "GetNameInfoW",
            &[sa6, 28, TEXT + 0x1c0, 64, TEXT + 0x240, 32, 0]
        ),
        0
    );
    assert_eq!(read_wide(&g, TEXT + 0x1c0), "::1");
    assert_eq!(read_wide(&g, TEXT + 0x240), "443");
    g.call("FreeAddrInfoW", &[ai6]);
    // Numeric getaddrinfo result: AF_INET, sockaddr length and network-order port/address.
    wide(&mut g, TEXT, "127.0.0.1");
    wide(&mut g, TEXT + 0x20, "443");
    assert_eq!(
        g.call("GetAddrInfoW", &[TEXT, TEXT + 0x20, 0, OUT + 0x10]),
        0
    );
    let ai = g.u64_at(OUT + 0x10);
    assert_ne!(ai, 0);
    assert_eq!(g.u32_at(ai + 4), 2);
    assert_eq!(g.u64_at(ai + 16), 16);
    let sa = g.u64_at(ai + 32);
    assert_eq!(g.u16_at(sa), 2);
    assert_eq!(g.u16_at(sa + 2), 443u16.to_be());
    let bytes = (0..4)
        .map(|i| g.memory.read_u8(sa + 4 + i).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(bytes, vec![127, 0, 0, 1]);
    g.call("FreeAddrInfoW", &[ai]);
    assert!(
        g.memory.read_u64(ai).is_err(),
        "FreeAddrInfoW unmaps the owned allocation"
    );
    // Numeric reverse lookup.
    let mut sa_bytes = [0u8; 16];
    sa_bytes[..2].copy_from_slice(&2u16.to_le_bytes());
    sa_bytes[2..4].copy_from_slice(&443u16.to_be_bytes());
    sa_bytes[4..8].copy_from_slice(&[127, 0, 0, 1]);
    g.memory.write_bytes(OUT + 0x40, &sa_bytes).unwrap();
    assert_eq!(
        g.call(
            "GetNameInfoW",
            &[OUT + 0x40, 16, TEXT + 0x80, 64, TEXT + 0x100, 32, 0]
        ),
        0
    );
    assert_eq!(read_wide(&g, TEXT + 0x80), "127.0.0.1");
    assert_eq!(read_wide(&g, TEXT + 0x100), "443");
    // Loopback LUID and stable GUID conversion.
    assert_eq!(g.call("ConvertInterfaceIndexToLuid", &[1, OUT + 0x60]), 0);
    let luid = g.u64_at(OUT + 0x60);
    assert_ne!(luid, 0);
    assert_eq!(
        g.call("ConvertInterfaceLuidToGuid", &[OUT + 0x60, OUT + 0x68]),
        0
    );
    assert_eq!(
        g.call("ConvertInterfaceLuidToIndex", &[OUT + 0x60, OUT + 0x90]),
        0
    );
    assert_eq!(g.u32_at(OUT + 0x90), 1);
    assert_eq!(
        g.call("ConvertInterfaceGuidToLuid", &[OUT + 0x68, OUT + 0x98]),
        0
    );
    assert_eq!(g.u64_at(OUT + 0x98), luid);
    g.memory.write_u64(OUT + 0x70, luid ^ 1).unwrap();
    assert_eq!(
        g.call("ConvertInterfaceLuidToIndex", &[OUT + 0x70, OUT + 0x90]),
        87
    );
    assert_eq!(g.u32_at(OUT + 0x90), 0);
    g.memory
        .write_u8(OUT + 0x68, g.memory.read_u8(OUT + 0x68).unwrap() ^ 1)
        .unwrap();
    assert_eq!(
        g.call("ConvertInterfaceGuidToLuid", &[OUT + 0x68, OUT + 0x98]),
        87
    );
    assert_eq!(g.u64_at(OUT + 0x98), 0);
    assert_eq!(g.call("ConvertInterfaceLuidToIndex", &[0, OUT + 0x90]), 87);
    assert_eq!(g.call("ConvertInterfaceGuidToLuid", &[OUT + 0x68, 0]), 87);
    assert_eq!(g.call("ConvertInterfaceIndexToLuid", &[2, OUT + 0x70]), 2);
    // Interface names round-trip in both Unicode and ASCII forms.
    assert_eq!(
        g.call("ConvertInterfaceLuidToNameW", &[OUT + 0x60, TEXT, 9]),
        0
    );
    assert_eq!(read_wide(&g, TEXT), "loopback");
    assert_eq!(
        g.call("ConvertInterfaceNameToLuidW", &[TEXT, OUT + 0x98]),
        0
    );
    assert_eq!(g.u64_at(OUT + 0x98), luid);
    assert_eq!(
        g.call("ConvertInterfaceLuidToNameW", &[OUT + 0x60, TEXT, 300]),
        0,
        "larger output buffers are valid even though interface names are capped"
    );
    assert_eq!(
        g.call("ConvertInterfaceLuidToNameW", &[OUT + 0x60, TEXT, 8]),
        8
    );
    wide(&mut g, TEXT, "Loopback");
    assert_eq!(
        g.call("ConvertInterfaceNameToLuidW", &[TEXT, OUT + 0x98]),
        123
    );
    assert_eq!(
        g.call("ConvertInterfaceLuidToNameA", &[OUT + 0x60, TEXT, 9]),
        0
    );
    assert_eq!(
        (0..9)
            .map(|i| g.memory.read_u8(TEXT + i).unwrap())
            .collect::<Vec<_>>(),
        b"loopback ".to_vec()
    );
    assert_eq!(
        g.call("ConvertInterfaceNameToLuidA", &[TEXT, OUT + 0x98]),
        0
    );
    assert_eq!(g.u64_at(OUT + 0x98), luid);
    assert_eq!(
        g.call("ConvertInterfaceLuidToNameA", &[OUT + 0x60, TEXT, 8]),
        8
    );
    assert_eq!(g.call("ConvertInterfaceNameToLuidA", &[0, OUT + 0x98]), 123);

    // The adapter's friendly alias round-trips through the alias conversion APIs.
    let alias_chars = "Xenora loopback".encode_utf16().count() as u64 + 1;
    assert_eq!(
        g.call(
            "ConvertInterfaceLuidToAlias",
            &[OUT + 0x60, TEXT, alias_chars]
        ),
        0
    );
    assert_eq!(read_wide(&g, TEXT), "Xenora loopback");
    assert_eq!(
        g.call("ConvertInterfaceAliasToLuid", &[TEXT, OUT + 0x98]),
        0
    );
    assert_eq!(g.u64_at(OUT + 0x98), luid);
    assert_eq!(
        g.call(
            "ConvertInterfaceLuidToAlias",
            &[OUT + 0x60, TEXT, alias_chars - 1]
        ),
        8
    );
    wide(&mut g, TEXT, "xenora loopback");
    assert_eq!(
        g.call("ConvertInterfaceAliasToLuid", &[TEXT, OUT + 0x98]),
        87
    );
    assert_eq!(g.u64_at(OUT + 0x98), 0);

    // RFC 2553 compatibility helpers expose the same loopback identity
    // without exposing error detail on failure.
    assert_eq!(g.call("if_indextoname", &[1, TEXT]), TEXT);
    assert_eq!(g.call("if_nametoindex", &[TEXT]), 1);
    assert_eq!(g.call("if_indextoname", &[2, TEXT]), 0);
    wide(&mut g, TEXT, "Loopback");
    assert_eq!(g.call("if_nametoindex", &[TEXT]), 0);

    // IPv4 prefix lengths convert to network-order contiguous masks and back.
    assert_eq!(g.call("ConvertLengthToIpv4Mask", &[24, OUT + 0x90]), 0);
    assert_eq!(g.u32_at(OUT + 0x90), 0x00ff_ffff);
    assert_eq!(
        g.call(
            "ConvertIpv4MaskToLength",
            &[u64::from(g.u32_at(OUT + 0x90)), OUT + 0x91]
        ),
        0
    );
    assert_eq!(g.memory.read_u8(OUT + 0x91).unwrap(), 24);
    assert_eq!(g.call("ConvertLengthToIpv4Mask", &[33, OUT + 0x90]), 87);
    assert_eq!(g.u32_at(OUT + 0x90), u32::MAX);
    assert_eq!(
        g.call("ConvertIpv4MaskToLength", &[0x00ff_ff7f, OUT + 0x91]),
        87
    );
    // The loopback-only machine has no ARP neighbor rows; the empty table is still sized and counted.
    g.memory.write_u32(OUT + 0x78, 3).unwrap();
    assert_eq!(g.call("GetIpNetTable", &[OUT + 0x300, OUT + 0x78, 0]), 122);
    assert_eq!(g.u32_at(OUT + 0x78), 4);
    assert_eq!(g.call("GetIpNetTable", &[OUT + 0x300, OUT + 0x78, 0]), 232);
    assert_eq!(g.u32_at(OUT + 0x300), 0);

    // IPv4 table has one loopback row.
    g.memory.write_u32(OUT + 0x78, 4).unwrap();
    assert_eq!(g.call("GetIpAddrTable", &[OUT + 0x80, OUT + 0x78, 0]), 122);
    assert_eq!(g.u32_at(OUT + 0x78), 28);
    assert_eq!(g.call("GetIpAddrTable", &[OUT + 0x80, OUT + 0x78, 0]), 0);
    assert_eq!(g.u32_at(OUT + 0x80), 1);
    assert_eq!(
        (0..4)
            .map(|i| g.memory.read_u8(OUT + 0x84 + i).unwrap())
            .collect::<Vec<_>>(),
        vec![127, 0, 0, 1]
    );
    assert_eq!(g.u16_at(OUT + 0x80 + 26), 1, "MIB_IPADDR_PRIMARY row type");

    // Unicast-row initialization uses the documented x64 layout and defaults.
    let row_init = OUT + 0x900;
    g.memory.write_bytes(row_init, &[0xaa; 80]).unwrap();
    assert_eq!(g.call("InitializeUnicastIpAddressEntry", &[row_init]), 0);
    assert_eq!(g.u64_at(row_init), 0, "address union is zeroed");
    assert_eq!(g.u64_at(row_init + 32), 0, "interface LUID is zeroed");
    assert_eq!(g.u32_at(row_init + 40), 0, "interface index is zeroed");
    assert_eq!(g.u32_at(row_init + 44), 16, "prefix origin unchanged");
    assert_eq!(g.u32_at(row_init + 48), 16, "suffix origin unchanged");
    assert_eq!(g.u32_at(row_init + 52), u32::MAX);
    assert_eq!(g.u32_at(row_init + 56), u32::MAX);
    assert_eq!(g.memory.read_u8(row_init + 60).unwrap(), 0xff);
    assert_eq!(g.memory.read_u8(row_init + 61).unwrap(), 0);
    assert_eq!(g.u64_at(row_init + 72), 0, "timestamp is zeroed");

    // Legacy interface queries expose the same one-interface machine.
    wide(
        &mut g,
        TEXT,
        r"\DEVICE\TCPIP_{58713751-7490-414E-A058-6C6F6F700001}",
    );
    assert_eq!(g.call("GetAdapterIndex", &[TEXT, OUT + 0x90]), 0);
    assert_eq!(g.u32_at(OUT + 0x90), 1);
    wide(
        &mut g,
        TEXT,
        r"\DEVICE\TCPIP_{58713751-7490-414e-a058-6c6f6f700001}",
    );
    assert_eq!(
        g.call("GetAdapterIndex", &[TEXT, OUT + 0x90]),
        0,
        "GUID hexadecimal digits are case-insensitive"
    );
    wide(
        &mut g,
        TEXT,
        r"\DEVICE\TCPIP_{58713751-7490-414E-A058-6C6F6F700002}",
    );
    assert_eq!(g.call("GetAdapterIndex", &[TEXT, OUT + 0x90]), 55);
    wide(&mut g, TEXT, "loopback");
    assert_eq!(g.call("GetAdapterIndex", &[TEXT, OUT + 0x90]), 87);
    assert_eq!(g.call("GetFriendlyIfIndex", &[0x1234_5678]), 0x0034_5678);
    assert_eq!(g.call("GetNumberOfInterfaces", &[OUT + 0x90]), 0);
    assert_eq!(g.u32_at(OUT + 0x90), 1);

    // Best-interface selection is honest about Xenora's loopback-only route machine.
    let loopback_ipaddr = u32::from_le_bytes([127, 0, 0, 1]);
    assert_eq!(
        g.call(
            "GetBestInterface",
            &[u64::from(loopback_ipaddr), OUT + 0x90]
        ),
        0
    );
    assert_eq!(g.u32_at(OUT + 0x90), 1);
    assert_eq!(g.call("GetBestInterface", &[0x0808_0808, OUT + 0x90]), 1168);
    let mut best_sa = [0u8; 28];
    best_sa[..2].copy_from_slice(&2u16.to_le_bytes());
    best_sa[4..8].copy_from_slice(&[127, 0, 0, 1]);
    g.memory.write_bytes(OUT + 0x700, &best_sa).unwrap();
    assert_eq!(g.call("GetBestInterfaceEx", &[OUT + 0x700, OUT + 0x90]), 0);
    assert_eq!(g.u32_at(OUT + 0x90), 1);
    best_sa[..2].copy_from_slice(&23u16.to_le_bytes());
    best_sa[4..8].copy_from_slice(&[0; 4]);
    best_sa[8..24].copy_from_slice(&std::net::Ipv6Addr::LOCALHOST.octets());
    g.memory.write_bytes(OUT + 0x700, &best_sa).unwrap();
    assert_eq!(g.call("GetBestInterfaceEx", &[OUT + 0x700, OUT + 0x90]), 0);
    assert_eq!(g.u32_at(OUT + 0x90), 1);
    best_sa[8..24].copy_from_slice(&[0; 16]);
    g.memory.write_bytes(OUT + 0x700, &best_sa).unwrap();
    assert_eq!(
        g.call("GetBestInterfaceEx", &[OUT + 0x700, OUT + 0x90]),
        1168
    );

    // MIB-II interface table and entry expose the same single software loopback.
    let if_table = OUT + 0x300;
    g.memory.write_u32(OUT + 0x78, 4).unwrap();
    assert_eq!(g.call("GetIfTable", &[if_table, OUT + 0x78, 0]), 122);
    assert_eq!(g.u32_at(OUT + 0x78), 864);
    assert_eq!(g.call("GetIfTable", &[if_table, OUT + 0x78, 0]), 0);
    assert_eq!(g.u32_at(if_table), 1);
    let row = if_table + 4;
    assert_eq!(
        read_wide(&g, row),
        r"\DEVICE\TCPIP_{58713751-7490-414E-A058-6C6F6F700001}"
    );
    assert_eq!(g.u32_at(row + 512), 1);
    assert_eq!(g.u32_at(row + 516), 24);
    assert_eq!(g.u32_at(row + 520), 65_535);
    assert_eq!(g.u32_at(row + 528), 0);
    assert_eq!(g.u32_at(row + 540), 1);
    assert_eq!(g.u32_at(row + 544), 5);
    assert_eq!(g.u32_at(row + 600), 15);
    assert_eq!(
        (0..15)
            .map(|i| g.memory.read_u8(row + 604 + i).unwrap())
            .collect::<Vec<_>>(),
        b"Xenora loopback".to_vec()
    );
    let entry = OUT + 0x500;
    g.memory.write_bytes(entry, &[0; 0x360]).unwrap();
    g.memory.write_u32(entry + 512, 1).unwrap();
    assert_eq!(g.call("GetIfEntry", &[entry]), 0);
    assert_eq!(g.u32_at(entry + 516), 24);
    assert_eq!(g.u32_at(entry + 600), 15);
    g.memory.write_u32(entry + 512, 2).unwrap();
    assert_eq!(g.call("GetIfEntry", &[entry]), 2);
    // Adapter structure uses the documented x64 length/index and loopback type fields.
    g.memory.write_u32(OUT + 0x78, 0).unwrap();
    assert_eq!(
        g.call("GetAdaptersAddresses", &[0, 0, 0, OUT + 0x200, OUT + 0x78]),
        122
    );
    let need = g.u32_at(OUT + 0x78);
    assert_eq!(need, 592);
    g.memory.write_u32(OUT + 0x78, need).unwrap();
    assert_eq!(
        g.call("GetAdaptersAddresses", &[0, 0, 0, OUT + 0x200, OUT + 0x78]),
        0
    );
    assert_eq!(g.u32_at(OUT + 0x200), 448);
    assert_eq!(g.u32_at(OUT + 0x204), 1);
    assert_eq!(g.u32_at(OUT + 0x268), 24);
    let unicast = g.u64_at(OUT + 0x218);
    assert_ne!(unicast, 0, "loopback exposes its IPv4 unicast address");
    assert_eq!(g.u32_at(unicast), 64);
    let unicast_sa = g.u64_at(unicast + 16);
    assert_eq!(g.u32_at(unicast + 24), 16);
    assert_eq!(g.u32_at(unicast + 40), 5, "NL_DAD_STATE Preferred");
    assert_eq!(g.memory.read_u8(unicast + 56).unwrap(), 8);
    assert_eq!(g.u16_at(unicast_sa), 2);
    assert_eq!(
        (0..4)
            .map(|i| g.memory.read_u8(unicast_sa + 4 + i).unwrap())
            .collect::<Vec<_>>(),
        vec![127, 0, 0, 1]
    );
    assert_eq!(
        g.u64_at(OUT + 0x200 + 176),
        0,
        "prefixes are omitted unless GAA_FLAG_INCLUDE_PREFIX is set"
    );
    g.memory.write_u32(OUT + 0x78, 0).unwrap();
    assert_eq!(
        g.call(
            "GetAdaptersAddresses",
            &[0, 0x10, 0, OUT + 0x200, OUT + 0x78]
        ),
        122
    );
    let prefix_need = g.u32_at(OUT + 0x78);
    assert_eq!(prefix_need, 648);
    g.memory.write_u32(OUT + 0x78, prefix_need).unwrap();
    assert_eq!(
        g.call(
            "GetAdaptersAddresses",
            &[0, 0x10, 0, OUT + 0x200, OUT + 0x78]
        ),
        0
    );
    let prefix = g.u64_at(OUT + 0x200 + 176);
    assert_ne!(prefix, 0);
    assert_eq!(g.u32_at(prefix), 40);
    assert_eq!(g.u32_at(prefix + 32), 8);
    let prefix_sa = g.u64_at(prefix + 16);
    assert_eq!(g.u16_at(prefix_sa), 2);
    assert_eq!(
        (0..4)
            .map(|i| g.memory.read_u8(prefix_sa + 4 + i).unwrap())
            .collect::<Vec<_>>(),
        vec![127, 0, 0, 0]
    );
    // AF_INET6 exposes the ::1 loopback unicast address without pretending to
    // have an IPv6 prefix or external route.
    g.memory.write_u32(OUT + 0x78, 0).unwrap();
    assert_eq!(
        g.call("GetAdaptersAddresses", &[23, 0, 0, OUT + 0x200, OUT + 0x78]),
        122
    );
    assert_eq!(g.u32_at(OUT + 0x78), 608);
    g.memory.write_u32(OUT + 0x78, 608).unwrap();
    assert_eq!(
        g.call("GetAdaptersAddresses", &[23, 0, 0, OUT + 0x200, OUT + 0x78]),
        0
    );
    let unicast6 = g.u64_at(OUT + 0x218);
    assert_ne!(unicast6, 0);
    assert_eq!(g.u32_at(unicast6 + 24), 28);
    assert_eq!(g.memory.read_u8(unicast6 + 56).unwrap(), 128);
    let sa6 = g.u64_at(unicast6 + 16);
    assert_eq!(g.u16_at(sa6), 23);
    assert_eq!(g.memory.read_u8(sa6 + 23).unwrap(), 1);
    g.memory.write_u32(OUT + 0x78, need).unwrap();
    assert_eq!(
        g.call("GetAdaptersAddresses", &[0, 1, 0, OUT + 0x200, OUT + 0x78]),
        0,
        "GAA_FLAG_SKIP_UNICAST suppresses the unicast chain"
    );
    assert_eq!(g.u64_at(OUT + 0x218), 0);
    assert_eq!(
        g.call("GetAdaptersAddresses", &[1, 0, 0, OUT + 0x200, OUT + 0x78]),
        87,
        "only AF_UNSPEC, AF_INET and AF_INET6 are valid families"
    );
    // Empty owner-PID UDP table is valid when the guest owns no UDP sockets.
    g.memory.write_u64(OUT + 0x300, 0).unwrap();
    assert_eq!(
        g.call(
            "GetExtendedUdpTable",
            &[OUT + 0x300, OUT + 0x310, 1, 2, 1, 0]
        ),
        0
    );
    let table = g.u64_at(OUT + 0x300);
    assert_ne!(table, 0);
    assert_eq!(g.u32_at(table), 0);
    g.call("FreeMibTable", &[table]);
}
