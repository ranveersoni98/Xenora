// SPDX-License-Identifier: GPL-3.0-or-later

use xenora_profile::config::{Hardware, Layers, SWITCHES, fingerprint};

const COMPILE: &str = "XENORA_METAL_MAX_CONCURRENT_COMPILE";
const PREWARM: &str = "XENORA_PSO_PREWARM";

#[test]
fn unknown_hardware_preserves_defaults_and_known_dimensions_compose() {
    let mut layers = Layers::default();
    assert!(layers.resolve().unwrap().matched.is_empty());
    for generation in 1..=5 {
        for (ram, tier, prewarm) in [
            (16, "below_24", false),
            (24, "from_24", false),
            (32, "from_32", true),
            (36, "from_36", true),
            (64, "from_36", true),
        ] {
            for fanless in [false, true] {
                layers.hardware = Hardware {
                    generation: Some(generation),
                    ram_gib: Some(ram),
                    fanless: Some(fanless),
                    concurrent_compile_supported: None,
                };
                let plan = layers.resolve().unwrap();
                assert_eq!(
                    plan.matched,
                    [
                        format!("m{generation}"),
                        tier.into(),
                        if fanless { "fanless" } else { "active" }.into()
                    ]
                );
                assert_eq!(plan.effective[COMPILE], ram >= 24 && !fanless);
                assert_eq!(plan.effective[PREWARM], prewarm);
            }
        }
    }
    layers.hardware = Hardware {
        generation: Some(6),
        ..Default::default()
    };
    assert!(layers.resolve().unwrap().matched.is_empty());
}

#[test]
fn precedence_and_runtime_constraint_are_distinct() {
    let mut layers = Layers {
        strict: true,
        ..Default::default()
    };
    layers.hardware.fanless = Some(true);
    layers.profile = "XENORA_METAL_MAX_CONCURRENT_COMPILE=true";
    assert!(layers.resolve().unwrap().effective[COMPILE]);
    layers.settings = "XENORA_METAL_MAX_CONCURRENT_COMPILE=false";
    assert!(!layers.resolve().unwrap().effective[COMPILE]);
    layers.workarounds = "XENORA_METAL_MAX_CONCURRENT_COMPILE=true";
    assert!(layers.resolve().unwrap().effective[COMPILE]);
    let off = [format!("{COMPILE}=0")];
    layers.explicit = &off;
    assert!(!layers.resolve().unwrap().effective[COMPILE]);
    layers.explicit = &[];
    layers.hardware.concurrent_compile_supported = Some(false);
    let plan = layers.resolve().unwrap();
    assert!(plan.intent[COMPILE]);
    assert!(!plan.effective[COMPILE]);
    assert_ne!(fingerprint(&plan.effective), fingerprint(&plan.intent));
    assert_eq!(plan.diagnostics.len(), 1);
}

#[test]
fn strict_checks_shadowed_keys_and_invalid_types_always_fail() {
    let mut layers = Layers {
        profile: "XENORA_PSO_PREWAR=true",
        settings: "XENORA_PSO_PREWARM=false",
        ..Default::default()
    };
    assert!(layers.resolve().unwrap().diagnostics[0].contains(PREWARM));
    layers.strict = true;
    assert!(layers.resolve().unwrap_err().contains(PREWARM));
    layers.strict = false;
    for bad in [
        "XENORA_PSO_PREWARM=1",
        "XENORA_PSO_PREWARM=true\nXENORA_PSO_PREWARM=false",
        "[",
    ] {
        layers.profile = bad;
        assert!(layers.resolve().is_err());
    }
}

#[test]
fn rollback_covers_registry_and_order_does_not_change_hash() {
    let mut assignments: Vec<_> = SWITCHES.iter().map(|key| format!("{key}=0")).collect();
    let resolve = |explicit: &[String]| {
        Layers {
            explicit,
            strict: true,
            ..Default::default()
        }
        .resolve()
    };
    let plan = resolve(&assignments).unwrap();
    assert_eq!(plan.effective.len(), SWITCHES.len());
    assert!(plan.effective.values().all(|enabled| !enabled));
    assignments.reverse();
    assert_eq!(plan.manifest(), resolve(&assignments).unwrap().manifest());
    assert_eq!(
        fingerprint(&plan.intent),
        fingerprint(&resolve(&assignments).unwrap().intent)
    );
    let safe = Layers {
        safe: true,
        profile: include_str!("../../../profiles/conservative.toml"),
        strict: true,
        ..Default::default()
    }
    .resolve()
    .unwrap();
    assert_eq!(safe.effective, plan.effective);
    assignments.push(format!("{PREWARM}=1"));
    assert!(resolve(&assignments).is_err());
    assert!(resolve(&[format!("{PREWARM}=true")]).is_err());
}

#[test]
fn manifest_records_unmatched_facts_and_fallbacks() {
    let plan = Layers {
        hardware: Hardware {
            generation: Some(6),
            concurrent_compile_supported: Some(false),
            ..Default::default()
        },
        ..Default::default()
    }
    .resolve()
    .unwrap();
    let manifest: toml::Table = plan.manifest().parse().unwrap();
    assert_eq!(manifest["hardware"]["generation"].as_integer(), Some(6));
    assert!(manifest["hardware"].get("fanless").is_none());
    assert_eq!(manifest["intent"][COMPILE].as_bool(), Some(true));
    assert_eq!(manifest["effective"][COMPILE].as_bool(), Some(false));
    assert_eq!(
        manifest["effective_hash"].as_str().unwrap(),
        fingerprint(&plan.effective)
    );
}
