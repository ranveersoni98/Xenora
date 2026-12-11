// SPDX-License-Identifier: GPL-3.0-or-later
mod support;
use p256::ecdsa::signature::hazmat::PrehashVerifier;
use p256::ecdsa::{Signature, VerifyingKey};
use support::{Guest, SCRATCH};
const CALLS: &[(&str, &str)] = &[
    ("bcrypt.dll", "BCryptOpenAlgorithmProvider"),
    ("bcrypt.dll", "BCryptCloseAlgorithmProvider"),
    ("bcrypt.dll", "BCryptGenerateKeyPair"),
    ("bcrypt.dll", "BCryptFinalizeKeyPair"),
    ("bcrypt.dll", "BCryptDestroyKey"),
    ("bcrypt.dll", "BCryptExportKey"),
    ("bcrypt.dll", "BCryptImportKeyPair"),
    ("bcrypt.dll", "BCryptSignHash"),
];
fn wide(g: &mut Guest, p: u64, s: &str) {
    let b = s
        .encode_utf16()
        .chain([0])
        .flat_map(u16::to_le_bytes)
        .collect::<Vec<_>>();
    g.memory.write_bytes(p, &b).unwrap();
}
#[test]
fn p256_lifecycle_and_signature() {
    let mut g = Guest::new(CALLS, &[]);
    let p = SCRATCH;
    wide(&mut g, p, "ECDSA_P256");
    wide(&mut g, p + 64, "ECCPUBLICBLOB");
    wide(&mut g, p + 128, "ECCPRIVATEBLOB");
    assert_eq!(
        g.call("BCryptOpenAlgorithmProvider", &[p + 200, p, 0, 0]),
        0
    );
    let alg = g.u64_at(p + 200);
    assert_eq!(
        g.call("BCryptGenerateKeyPair", &[alg, p + 208, 384, 0]),
        0xc000000d
    );
    assert_eq!(g.call("BCryptGenerateKeyPair", &[alg, p + 208, 256, 0]), 0);
    let key = g.u64_at(p + 208);
    assert_eq!(
        g.call("BCryptExportKey", &[key, 0, p + 64, 0, 0, p + 224, 0]),
        0xc0000184
    );
    assert_eq!(g.call("BCryptFinalizeKeyPair", &[key, 0]), 0);
    assert_eq!(g.call("BCryptFinalizeKeyPair", &[key, 0]), 0xc0000184);
    assert_eq!(
        g.call("BCryptExportKey", &[key, 0, p + 64, 0, 0, p + 224, 0]),
        0
    );
    assert_eq!(g.u32_at(p + 224), 72);
    assert_eq!(
        g.call(
            "BCryptExportKey",
            &[key, 0, p + 64, p + 256, 71, p + 224, 0]
        ),
        0xc0000023
    );
    assert_eq!(
        g.call(
            "BCryptExportKey",
            &[key, 0, p + 64, p + 256, 72, p + 224, 0]
        ),
        0
    );
    assert_eq!(
        g.call(
            "BCryptExportKey",
            &[key, 0, p + 128, p + 384, 104, p + 224, 0]
        ),
        0
    );
    assert_eq!(
        g.call(
            "BCryptImportKeyPair",
            &[alg, 0, p + 128, p + 216, p + 384, 104, 0]
        ),
        0
    );
    let imported = g.u64_at(p + 216);
    assert_eq!(
        g.call(
            "BCryptImportKeyPair",
            &[alg, 0, p + 64, p + 232, p + 256, 72, 0]
        ),
        0
    );
    let pubkey = g.u64_at(p + 232);
    let digest = [0x37u8; 32];
    g.memory.write_bytes(p + 512, &digest).unwrap();
    assert_eq!(
        g.call(
            "BCryptSignHash",
            &[pubkey, 0, p + 512, 32, p + 576, 64, p + 224, 0]
        ),
        0xc0000184
    );
    assert_eq!(
        g.call(
            "BCryptSignHash",
            &[imported, 0, p + 512, 32, 0, 0, p + 224, 0]
        ),
        0
    );
    assert_eq!(g.u32_at(p + 224), 64);
    assert_eq!(
        g.call(
            "BCryptSignHash",
            &[imported, 0, p + 512, 32, p + 576, 64, p + 224, 0]
        ),
        0
    );
    let mut point = [0u8; 65];
    point[0] = 4;
    g.memory.read_bytes(p + 264, &mut point[1..]).unwrap();
    let mut sig = [0u8; 64];
    g.memory.read_bytes(p + 576, &mut sig).unwrap();
    let vk = VerifyingKey::from_sec1_bytes(&point).unwrap();
    let sig = Signature::from_slice(&sig).unwrap();
    assert!(vk.verify_prehash(&digest, &sig).is_ok());
    assert!(vk.verify_prehash(&[0x38; 32], &sig).is_err());
    for h in [key, imported, pubkey] {
        assert_eq!(g.call("BCryptDestroyKey", &[h]), 0);
        assert_eq!(g.call("BCryptDestroyKey", &[h]), 0xc0000008);
    }
    assert_eq!(g.call("BCryptCloseAlgorithmProvider", &[alg, 0]), 0);
}
