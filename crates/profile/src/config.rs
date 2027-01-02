// SPDX-License-Identifier: GPL-3.0-or-later

//! Deterministic launch policy. Values request runtime switches; actual device
//! support and successful activation remain the runtime's responsibility.

use std::collections::BTreeMap;

/// Registered default-on switches with a documented `=0` opt-out.
pub const SWITCHES: &[&str] = &[
    "XENORA_BINARY_ARCHIVE",
    "XENORA_BINARY_ARCHIVE_AUTOSAVE",
    "XENORA_HOST_QOS",
    "XENORA_LIBRARY_CACHE",
    "XENORA_METALFX_PREWARM",
    "XENORA_METAL_MAX_CONCURRENT_COMPILE",
    "XENORA_PSO_PREWARM",
    "XENORA_TEXTURE_CACHE",
];

/// Known facts only. Missing dimensions leave their defaults unchanged.
#[derive(Default, Debug, Clone, Copy)]
pub struct Hardware {
    /// Numeric M-series generation. Future generations skip generation policy.
    pub generation: Option<u16>,
    /// Physical memory in GiB.
    pub ram_gib: Option<u32>,
    /// True for passive cooling, false for active cooling.
    pub fanless: Option<bool>,
    /// Runtime selector probe, independent of chip model.
    pub concurrent_compile_supported: Option<bool>,
}

/// Inputs in increasing priority, followed by mandatory safety constraints.
#[derive(Default)]
pub struct Layers<'a> {
    /// Facts used for hardware policy and final capability checks.
    pub hardware: Hardware,
    /// Flat TOML of boolean switches.
    pub profile: &'a str,
    /// Title-local flat TOML.
    pub settings: &'a str,
    /// Optional title workarounds after settings.
    pub workarounds: &'a str,
    /// Explicit environment or command assignments, each `KEY=0` or `KEY=1`.
    pub explicit: &'a [String],
    /// Force every registered switch off at the final layer.
    pub safe: bool,
    /// Reject unknown keys; otherwise report each ignored key.
    pub strict: bool,
}

/// Canonically ordered environment names and requested states.
pub type Settings = BTreeMap<&'static str, bool>;

/// A fully validated plan. Resolution never mutates the process environment.
#[derive(Debug)]
pub struct Plan {
    /// Input facts retained even when no policy table matches.
    pub hardware: Hardware,
    /// Matched policy tables, lowest priority first.
    pub matched: Vec<String>,
    /// User intent before mandatory fallbacks.
    pub intent: Settings,
    /// Final switches after fallbacks.
    pub effective: Settings,
    /// Ignored keys and applied safety constraints.
    pub diagnostics: Vec<String>,
}

impl Plan {
    /// Deterministic TOML of requested launch switches. Missing facts are unknown.
    pub fn manifest(&self) -> String {
        let mut text = format!(
            "schema = 1\nintent_hash = \"{}\"\neffective_hash = \"{}\"\nmatched = {:?}\n\n[hardware]\n",
            fingerprint(&self.intent),
            fingerprint(&self.effective),
            self.matched
        );
        let hw = self.hardware;
        if let Some(generation) = hw.generation {
            text.push_str(&format!("generation = {generation}\n"));
        }
        if let Some(ram) = hw.ram_gib {
            text.push_str(&format!("ram_gib = {ram}\n"));
        }
        if let Some(fanless) = hw.fanless {
            text.push_str(&format!("fanless = {fanless}\n"));
        }
        if let Some(supported) = hw.concurrent_compile_supported {
            text.push_str(&format!("concurrent_compile_supported = {supported}\n"));
        }
        for (name, settings) in [("intent", &self.intent), ("effective", &self.effective)] {
            text.push_str(&format!("\n[{name}]\n"));
            for (key, value) in settings {
                text.push_str(&format!("{key} = {value}\n"));
            }
        }
        text
    }
}

/// BLAKE3 of sorted `KEY=0\n` or `KEY=1\n` records with a schema prefix.
pub fn fingerprint(settings: &Settings) -> String {
    let mut hash = blake3::Hasher::new();
    hash.update(b"xenora-switches-v1\n");
    for (key, enabled) in settings {
        hash.update(key.as_bytes());
        hash.update(if *enabled { b"=1\n" } else { b"=0\n" });
    }
    hash.finalize().to_hex().to_string()
}

fn distance(left: &str, right: &str) -> usize {
    let mut row: Vec<_> = (0..=right.len()).collect();
    for (i, a) in left.bytes().enumerate() {
        let mut diagonal = row[0];
        row[0] = i + 1;
        for (j, b) in right.bytes().enumerate() {
            let cost = (diagonal + usize::from(a != b)).min(1 + row[j].min(row[j + 1]));
            diagonal = std::mem::replace(&mut row[j + 1], cost);
        }
    }
    row[right.len()]
}

fn apply(
    values: &mut Settings,
    table: &toml::Table,
    source: &str,
    strict: bool,
    diagnostics: &mut Vec<String>,
) -> Result<(), String> {
    for (key, value) in table {
        if let Some(slot) = values.get_mut(key.as_str()) {
            *slot = value
                .as_bool()
                .ok_or_else(|| format!("{source}: {key} requires a boolean"))?;
        } else {
            let mut message = format!("{source}: unknown switch {key:?}");
            if key.len() <= 64
                && let Some(candidate) = SWITCHES.iter().min_by_key(|other| distance(key, other))
                && distance(key, candidate) <= 3
            {
                message.push_str(&format!("; did you mean {candidate}?"));
            }
            if strict {
                return Err(message);
            }
            diagnostics.push(message);
        }
    }
    Ok(())
}

fn parse(source: &str, text: &str) -> Result<toml::Table, String> {
    text.parse().map_err(|error| format!("{source}: {error}"))
}

impl Layers<'_> {
    /// Resolve defaults, hardware, profile, settings (then workarounds),
    /// explicit overrides and fallbacks. Duplicate assignments in a layer fail.
    pub fn resolve(&self) -> Result<Plan, String> {
        let mut intent: Settings = SWITCHES.iter().map(|&key| (key, true)).collect();
        let mut diagnostics = Vec::new();
        let mut matched = Vec::new();
        let hw = self.hardware;
        if hw.generation == Some(0) || hw.ram_gib == Some(0) {
            return Err("generation and RAM must be positive".into());
        }
        if let Some(generation @ 1..=5) = hw.generation {
            matched.push(format!("m{generation}"));
        }
        if let Some(ram) = hw.ram_gib {
            matched.push(
                match ram {
                    ..=23 => "below_24",
                    24..=31 => "from_24",
                    32..=35 => "from_32",
                    _ => "from_36",
                }
                .into(),
            );
        }
        if let Some(fanless) = hw.fanless {
            matched.push(if fanless { "fanless" } else { "active" }.into());
        }
        let policy = parse("hardware", include_str!("../../../profiles/hardware.toml"))?;
        for name in &matched {
            let table = policy
                .get(name)
                .and_then(toml::Value::as_table)
                .ok_or_else(|| format!("missing hardware policy {name}"))?;
            apply(&mut intent, table, name, true, &mut diagnostics)?;
        }
        for (name, text) in [
            ("profile", self.profile),
            ("settings", self.settings),
            ("workarounds", self.workarounds),
        ] {
            apply(
                &mut intent,
                &parse(name, text)?,
                name,
                self.strict,
                &mut diagnostics,
            )?;
        }
        let mut explicit = toml::Table::new();
        for assignment in self.explicit {
            let Some((key, value @ ("0" | "1"))) = assignment.split_once('=') else {
                return Err("expected KEY=0 or KEY=1".into());
            };
            if key.is_empty()
                || explicit
                    .insert(key.into(), toml::Value::Boolean(value == "1"))
                    .is_some()
            {
                return Err(format!("empty or repeated switch {key:?}"));
            }
        }
        apply(
            &mut intent,
            &explicit,
            "explicit",
            self.strict,
            &mut diagnostics,
        )?;
        let mut effective = intent.clone();
        for (&key, enabled) in &mut effective {
            let reason = if self.safe {
                "safe mode"
            } else if key == "XENORA_METAL_MAX_CONCURRENT_COMPILE"
                && hw.concurrent_compile_supported == Some(false)
            {
                "runtime selector unavailable"
            } else {
                continue;
            };
            if *enabled {
                *enabled = false;
                diagnostics.push(format!("{key}=0: {reason}"));
            }
        }
        Ok(Plan {
            hardware: hw,
            matched,
            intent,
            effective,
            diagnostics,
        })
    }
}
