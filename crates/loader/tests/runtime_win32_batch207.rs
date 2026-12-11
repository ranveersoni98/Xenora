// SPDX-License-Identifier: GPL-3.0-or-later
mod support;
use support::{Guest, SCRATCH};
const W: &str = "winhttp.dll";
const CALLS: &[(&str, &str)] = &[
    (W, "WinHttpOpen"),
    (W, "WinHttpGetProxyForUrl"),
    (W, "WinHttpCloseHandle"),
    ("kernel32.dll", "GetLastError"),
];
fn put(g: &mut Guest, p: u64, s: &str) {
    g.memory
        .write_bytes(
            p,
            &s.encode_utf16()
                .chain([0])
                .flat_map(u16::to_le_bytes)
                .collect::<Vec<_>>(),
        )
        .unwrap();
}
#[test]
fn discovery_and_provisioned_pac() {
    let mut g = Guest::new(CALLS, &[]);
    let p = SCRATCH;
    let opt = p + 512;
    let out = p + 576;
    put(&mut g, p, "http://localhost/example");
    put(&mut g, p + 256, "http://localhost/proxy.pac");
    g.memory.write_bytes(opt, &[0; 32]).unwrap();
    g.memory.write_bytes(out, &[0xa5; 24]).unwrap();
    let h = g.call("WinHttpOpen", &[0, 1, 0, 0, 0]);
    assert_ne!(h, 0);
    g.memory.write_u32(opt, 1).unwrap();
    g.memory.write_u32(opt + 4, 3).unwrap();
    assert_eq!(g.call("WinHttpGetProxyForUrl", &[h, p, opt, out]), 0);
    assert_eq!(g.error(), 12180);
    assert_eq!(g.u32_at(out), 0xa5a5a5a5);
    g.memory.write_u32(opt, 2).unwrap();
    g.memory.write_u32(opt + 4, 0).unwrap();
    g.memory.write_u64(opt + 8, p + 256).unwrap();
    assert_eq!(g.call("WinHttpGetProxyForUrl", &[h, p, opt, out]), 0);
    assert_eq!(g.error(), 12167);
    assert!(!g.state.provision_winhttp_direct_pac207(
        "http://localhost/proxy.pac",
        "function FindProxyForURL(url,host){return\n\"DIRECT\";}"
    ));
    assert!(g.state.provision_winhttp_direct_pac207(
        "http://localhost/proxy.pac",
        "function FindProxyForURL(url, host) { return \"DIRECT\"; }"
    ));
    assert_eq!(g.call("WinHttpGetProxyForUrl", &[h, p, opt, out]), 1);
    assert_eq!(g.u32_at(out), 1);
    assert_eq!(g.u64_at(out + 8), 0);
    assert_eq!(g.u64_at(out + 16), 0);
    assert_eq!(g.call("WinHttpCloseHandle", &[h]), 1);
    assert_eq!(g.call("WinHttpGetProxyForUrl", &[h, p, opt, out]), 0);
    assert_eq!(g.error(), 6);
}
