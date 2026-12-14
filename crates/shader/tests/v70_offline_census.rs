// SPDX-License-Identifier: GPL-3.0-or-later
//! PHOENIX_V70_OFFLINE_CENSUS: full-translation sweep over every captured
//! shader container in a local capture directory, plus a baseline-vs-current
//! regression comparison. Captures are never committed; they come from a
//! guest run with XENORA_PHOENIX_CAPTURE_DIR set.
//!
//! The test stays `#[ignore]`d and env-gated, so the default test suite is
//! unchanged. Modes (all run with `--ignored --nocapture`):
//!
//! Sweep one directory:
//!   V70_CAPTURE_DIR=artifacts/phoenix-shaders.XXXXXX \
//!     cargo test -p xenora-shader --test v70_offline_census -- --ignored --nocapture
//! Optional: V70_OUTPUT_TSV=<path> writes one TSV row per shader
//! (name, stage, outcome, boundary, group, offset, fingerprint, bytes,
//! elapsed_ms, detail) for later comparison; V70_LIMIT=<n> caps the file
//! count (after sorting); V70_TIMEOUT_MS=<n> sets the per-shader soft
//! budget (default 5000; a shader that exceeds it is reported
//! `timeout-ish` and its worker thread is abandoned, not cancelled --
//! see below); V70_PRODUCER_REPORT=1 additionally prints the pre-existing
//! producer-site report for the V66 derived-pointer refusal.
//!
//! Compare two sweeps (groups: newly-translated, REGRESSIONS,
//! output-changed, other-reason-now, plus only-in-baseline/current):
//!   V70_CAPTURE_DIR=<current> V70_BASELINE_TSV=<baseline.tsv> ...
//!   V70_CAPTURE_DIR=<current> V70_BASELINE_DIR=<baseline> ...
//! The TSV form is the cross-code-change form: capture a baseline TSV with
//! the old code, then compare it against a sweep with the new code. The
//! dir form re-sweeps both directories in-process (same directory twice
//! must diff to zero -- the sanity check). V70_COMPARE_LIST_MAX=<n> caps
//! printed group members (default 20); counts are always full.
//!
//! ## Stage boundary (where this sweep stops, and why)
//!
//! Production graphics translation (loader `phoenix_v44_create_numeric` ->
//! `phoenix_v66_stage` -> `phoenix_v46_create_explicit`, final step
//! `compile_graphics_with_stage_abi_and_enabled_color_targets` in this
//! crate) cannot be replayed from a capture directory alone, for three
//! independent reasons:
//!
//! 1. It is a *pair* translation. Captures are deduplicated individual
//!    stages (`phoenix-<pid>-NNN-{VS,PS}-slot86`); capture adjacency is
//!    not pairing evidence (a repeated partner is deduplicated away, so
//!    consecutive captures are routinely not a pipeline pair).
//! 2. The `GraphicsAbi` it lifts against is built by loader stage
//!    planning from the root-signature layout and the pipeline spec's
//!    vertex layout, plus a texture plan over guest descriptor memory.
//!    None of that is in a capture: the slot86 sidecar carries only
//!    stage/bytes/wave32/vgprs and the roots/used record tuples.
//! 3. Relocation record rewriting (`phoenix_v50_relocate_stage`) is
//!    loader-internal; only its shader-crate probes (`phoenix_v58_*`,
//!    `phoenix_v66_dynamic_table_loads`) are callable here.
//!
//! Inventing a partner and an ABI would measure the invented inputs, not
//! the shaders, so the sweep stops at the deepest shader-crate boundary
//! that needs no invented state, in production V44 order:
//!
//! * VS/PS (boundary `admission`): fetch-call s_nop normalization (VS,
//!   census normalization matching the previous census, non-fatal on
//!   error) -> `phoenix_v47_graphics_extent` -> if a sidecar is present,
//!   dynamic-descriptor proof (`phoenix_v66_dynamic_table_loads`, table
//!   and sampler roots) and relocation proof
//!   (`phoenix_v58_descriptor_origins`; its output code becomes the
//!   working code, but the loader's record rewriting is not replayed) ->
//!   `phoenix_v33b_graphics_code` -> `phoenix_v66_stage_pointers` ->
//!   `phoenix_v65_descriptor_contract` -> `phoenix_v60_indexed_resources`
//!   -> `phoenix_v46_sample_pairs` -> `phoenix_v70_load_resources`.
//!   First refusal wins (the previous census counted every family
//!   independently; family tallies therefore differ by design).
//!   A sidecar-less capture (XDAT vertex/pixel) skips the dynamic and
//!   relocation proofs and defaults `wave32` to false (the flag lives in
//!   the sidecar/record, which such captures do not carry), so its V33B
//!   gate is the strict Wave64-form check.
//!   Dynamic-SMEM admission mirrors the loader default (on unless
//!   `XENORA_PHOENIX_V66_DYNAMIC_SMEM=0`); the V65 dynamic opt-in mirrors
//!   `XENORA_PHOENIX_V64_NATIVE_TABLES=1`. `XENORA_PHOENIX_V63_INTERP_M0=1`
//!   is set for the sweep (the lifter/gate read it); `XENORA_SLOT86_TRACE`
//!   is deliberately not set, as its library-side prints would flood the
//!   census without changing any return value.
//! * CS (`*-compute-*` / `*-CS-*`, boundary `lift-emit`): full
//!   `xenora_shader::compile` lift+emit. This is the same probe
//!   production itself uses for wave32 compute (loader CCI census), and
//!   it is explicitly *not* production dispatch readiness: `compile` is
//!   the synthetic Wave32 fixture ABI, and XDAT captures carry no wave32
//!   flag, so `ok` here means only "the synthetic fixture lifter accepts
//!   these bytes".
//! * Unknown tags (boundary `decode-only`): `phoenix_v8_native_decode_census`.
//!
//! `ok` therefore always means "accepted up to the stated boundary", and
//! the boundary column is part of every row. Malformed containers never
//! panic the sweep: each shader runs in its own thread under
//! `catch_unwind` with a timeout; panics and timeouts are counted as
//! outcomes and printed by name (loud), and the sweep continues.
use std::collections::BTreeMap;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::mpsc;
use std::time::{Duration, Instant};
use xenora_decoder::{Architecture, Instruction};
use xenora_shader::CompileError;

/// One row of a sweep, and one line of the TSV exchange format.
/// Column order is the TSV contract; `V70_BASELINE_TSV` parsing validates it.
const TSV_HEADER: &str =
    "name\tstage\toutcome\tboundary\tgroup\toffset\tfingerprint\tbytes\telapsed_ms\tdetail";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Outcome {
    Ok,
    Refused,
    Panic,
    TimeoutIsh,
}

impl Outcome {
    fn as_str(self) -> &'static str {
        match self {
            Outcome::Ok => "ok",
            Outcome::Refused => "refused",
            Outcome::Panic => "panic",
            Outcome::TimeoutIsh => "timeout-ish",
        }
    }
    fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "ok" => Outcome::Ok,
            "refused" => Outcome::Refused,
            "panic" => Outcome::Panic,
            "timeout-ish" => Outcome::TimeoutIsh,
            _ => return None,
        })
    }
}

#[derive(Clone, Debug)]
struct Row {
    name: String,
    stage: String,
    outcome: Outcome,
    boundary: String,
    /// Refusal grouping key with the byte offset stripped (see
    /// `refusal_from_compile_error` / `strip_offsets`). "-" when ok.
    group: String,
    offset: Option<usize>,
    /// "-" when no output was produced. See `sha256_hex` for the pinned
    /// fingerprint definition.
    fingerprint: String,
    bytes: usize,
    elapsed_ms: u128,
    detail: String,
}

/// Result of translating one shader inside its worker thread.
struct Draft {
    ok: bool,
    boundary: &'static str,
    group: String,
    offset: Option<usize>,
    fingerprint: String,
    detail: String,
}

impl Draft {
    fn refused(
        boundary: &'static str,
        group: String,
        offset: Option<usize>,
        detail: String,
    ) -> Self {
        Self {
            ok: false,
            boundary,
            group,
            offset,
            fingerprint: "-".into(),
            detail: sanitize(&detail),
        }
    }
    fn refused_static(boundary: &'static str, step: &str, reason: &str) -> Self {
        Self::refused(
            boundary,
            format!("{step}:{}", strip_offsets(reason)),
            None,
            reason.to_string(),
        )
    }
}

/// One-line, TSV-safe, length-capped detail text.
fn sanitize(text: &str) -> String {
    text.chars()
        .map(|c| {
            if matches!(c, '\t' | '\n' | '\r') {
                ' '
            } else {
                c
            }
        })
        .take(240)
        .collect()
}

/// Strip `0x...` literals from a `&'static str` refusal reason so the
/// grouping key is offset-free. Structured `CompileError` offsets never
/// reach this function (they are separate fields); this covers only the
/// free-form analysis reasons, which carry no other per-site numbers --
/// the token-internal digits in names like `V47` are not `0x` literals
/// and are preserved.
fn strip_offsets(reason: &str) -> String {
    let mut out = String::with_capacity(reason.len());
    let bytes = reason.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'0' && bytes.get(i + 1) == Some(&b'x') {
            out.push_str("0x#");
            i += 2;
            while i < bytes.len() && bytes[i].is_ascii_hexdigit() {
                i += 1;
            }
        } else {
            // Reasons are ASCII literals; push one byte at a time only
            // within ASCII runs (non-ASCII falls through as UTF-8-safe
            // because `reason` is a &'static str from this crate).
            let ch_len = utf8_len(bytes[i]);
            out.push_str(&reason[i..i + ch_len]);
            i += ch_len;
        }
    }
    out
}

fn utf8_len(first: u8) -> usize {
    if first < 0x80 {
        1
    } else if first >= 0xf0 {
        4
    } else if first >= 0xe0 {
        3
    } else {
        2
    }
}

/// Grouping key + offset for a structured `CompileError`, reusing the
/// existing taxonomy as-is (no error-type refactoring this round: the
/// variants already separate the offset from the reason, except where
/// noted in the file header / final report).
///
/// Taxonomy gaps, measured not fixed here:
/// * `GraphicsLink` / `GraphicsAbi` carry only a reason (no offset --
///   link/ABI errors are not per-instruction, so that is by design).
/// * `DecodeErrorKind::UnsupportedOpcode` carries the offending `word`
///   and `InvalidBranchTarget` the `target`; both are per-site values,
///   so the group keeps only the kind (and the mnemonic for
///   `UnsupportedForm`); the full values stay in the detail text.
/// * `DescriptorProvenance` carries `register`; the group keeps only
///   `expected`, the register stays in the detail text.
fn refusal_from_compile_error(error: &CompileError) -> (String, Option<usize>) {
    match error {
        CompileError::InvalidLength { .. } => ("invalid-length".to_string(), None),
        CompileError::Decode(decode) => {
            let group = match &decode.kind {
                xenora_decoder::DecodeErrorKind::Truncated { .. } => "decode:Truncated".to_string(),
                xenora_decoder::DecodeErrorKind::UnsupportedOpcode { .. } => {
                    "decode:UnsupportedOpcode".to_string()
                }
                xenora_decoder::DecodeErrorKind::UnsupportedForm { mnemonic, .. } => {
                    format!("decode:UnsupportedForm:{mnemonic}")
                }
                xenora_decoder::DecodeErrorKind::InvalidBranchTarget { .. } => {
                    "decode:InvalidBranchTarget".to_string()
                }
            };
            (group, Some(decode.offset))
        }
        CompileError::GraphicsStage { stage, error } => {
            let (group, offset) = refusal_from_compile_error(error);
            (format!("{stage}:{group}"), offset)
        }
        CompileError::GraphicsLink { reason } => (format!("graphics-link:{reason}"), None),
        CompileError::GraphicsAbi { reason } => (format!("graphics-abi:{reason}"), None),
        CompileError::Verify { offset, reason } => (format!("verify:{reason}"), Some(*offset)),
        CompileError::DescriptorProvenance {
            offset, expected, ..
        } => (format!("descriptor-provenance:{expected}"), Some(*offset)),
    }
}

/// Pinned output fingerprint: lowercase hex SHA-256 over
/// `domain || 0x00 || for each part: (u64le byte length || part bytes)`,
/// with `sha2` 0.10 (the crate's existing dependency, also its
/// translation-cache key hash). Domains are versioned so a boundary or
/// format change cannot silently collide with an old baseline:
/// * `v70.graphics-decoded-v1` -- VS/PS admission-ok: the decoder text
///   (`{offset:04x}: {instruction}` lines) of the working (post-v58 when
///   a sidecar was present) extent code. Intermediate IR, not MSL: no
///   MSL is emitted at this boundary.
/// * `v70.compute-msl-v1` -- CS lift-ok: the emitted MSL text.
/// * `v70.decode-v1` / `v70.decode-raw-v1` -- unknown-tag decode-ok:
///   decoder text, or the raw code bytes when the full buffer does not
///   decode (padding the census trims).
fn sha256_hex(domain: &str, parts: &[&[u8]]) -> String {
    use sha2::Digest;
    let mut hasher = sha2::Sha256::new();
    hasher.update(domain.as_bytes());
    hasher.update([0u8]);
    for part in parts {
        hasher.update((part.len() as u64).to_le_bytes());
        hasher.update(part);
    }
    hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn decoded_text(code: &[u8]) -> Result<String, xenora_decoder::DecodeError> {
    Ok(xenora_decoder::decode(Architecture::Gfx1030, code)?
        .iter()
        .map(|node| node.to_string())
        .collect::<Vec<_>>()
        .join("\n"))
}

/// Slot86 sidecar (`<name>.txt`): stage / wave32 / vgprs head fields plus
/// the roots and used record tuples, in the capture writer's field order.
struct Sidecar {
    stage: Option<String>,
    wave32: bool,
    roots: Vec<(u32, u32, u32, u32, u8, u8)>, // kind, table_offset_dwords, words, register, user_data, root_slot
    used: Vec<(u8, u8, u32, u32, u32, u8, u8, u8)>, // kind, root_kind, table_offset_dwords, register, stride, descriptor_words, user_data, root_slot
}

fn parse_sidecar(text: &str) -> Sidecar {
    let stage = text
        .split_whitespace()
        .find_map(|token| token.strip_prefix("stage="))
        .map(str::to_string);
    Sidecar {
        stage,
        wave32: text.contains("wave32=true"),
        roots: parse_roots(text),
        used: parse_used(text),
    }
}

/// Parse (kind, table_offset_dwords, words, register, user_data, root_slot)
/// tuples from a capture sidecar's roots list, in field order.
fn parse_roots(text: &str) -> Vec<(u32, u32, u32, u32, u8, u8)> {
    let Some(start) = text.find("roots=[") else {
        return Vec::new();
    };
    let rest = &text[start + 7..];
    let Some(end) = rest.find("] used=") else {
        return Vec::new();
    };
    let body = &rest[..end];
    let nums: Vec<u32> = parse_i64s(body).into_iter().map(|v| v as u32).collect();
    nums.chunks_exact(6)
        .map(|c| (c[0], c[1], c[2], c[3], c[4] as u8, c[5] as u8))
        .collect()
}

/// Parse (kind, root_kind, table_offset_dwords, register, stride,
/// descriptor_words, user_data, root_slot) from a sidecar used list.
fn parse_used(text: &str) -> Vec<(u8, u8, u32, u32, u32, u8, u8, u8)> {
    let Some(start) = text.find("used=[") else {
        return Vec::new();
    };
    let rest = &text[start + 6..];
    let Some(end) = rest.rfind(']') else {
        return Vec::new();
    };
    let body = &rest[..end];
    let nums: Vec<u32> = parse_i64s(body).into_iter().map(|v| v as u32).collect();
    nums.chunks_exact(8)
        .map(|c| {
            (
                c[0] as u8, c[1] as u8, c[2], c[3], c[4], c[5] as u8, c[6] as u8, c[7] as u8,
            )
        })
        .collect()
}

fn parse_i64s(body: &str) -> Vec<i64> {
    body.split(|c: char| !(c.is_ascii_digit() || c == '-'))
        .filter(|t| !t.is_empty() && *t != "-")
        .filter_map(|t| t.parse::<i64>().ok())
        .collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StageKind {
    Vertex,
    Pixel,
    Compute,
    Unknown,
}

impl StageKind {
    fn label(self) -> &'static str {
        match self {
            StageKind::Vertex => "VS",
            StageKind::Pixel => "PS",
            StageKind::Compute => "CS",
            StageKind::Unknown => "UNKNOWN",
        }
    }
}

fn classify(name: &str, sidecar: &Option<Sidecar>) -> StageKind {
    if let Some(sidecar) = sidecar {
        match sidecar.stage.as_deref() {
            Some("VS") => return StageKind::Vertex,
            Some("PS") => return StageKind::Pixel,
            Some("CS") => return StageKind::Compute,
            _ => {}
        }
    }
    if name.contains("-VS-") || name.contains("-vertex-") {
        StageKind::Vertex
    } else if name.contains("-PS-") || name.contains("-pixel-") {
        StageKind::Pixel
    } else if name.contains("-compute-") || name.contains("-CS-") {
        StageKind::Compute
    } else {
        StageKind::Unknown
    }
}

/// Build V58 descriptor origins from the sidecar record the way the
/// loader's relocation does (kind/root_kind matching, exactly one root),
/// without replaying the loader's record rewriting.
fn build_origins(
    sidecar: &Sidecar,
) -> Result<(Vec<xenora_shader::PhoenixV50DescriptorOrigin>, Vec<u8>), Draft> {
    let mut origins = Vec::new();
    let mut compact: Vec<u8> = Vec::new();
    for u in &sidecar.used {
        if !matches!(u.1, 3 | 5) || !matches!(u.0, 0 | 1 | 2) {
            continue;
        }
        let matching: Vec<_> = sidecar
            .roots
            .iter()
            .filter(|r| {
                r.0 == u32::from(u.1) && r.5 == u.7 && r.3 == u.3 && r.1 == u.2 && r.4 == u.6
            })
            .collect();
        match matching.len() {
            1 => {}
            0 => {
                return Err(Draft::refused(
                    "admission",
                    "v50-origin-match:none".into(),
                    None,
                    format!("used {u:?} has no matching root"),
                ));
            }
            _ => {
                return Err(Draft::refused(
                    "admission",
                    "v50-origin-match:multiple".into(),
                    None,
                    format!("used {u:?} matches {} roots", matching.len()),
                ));
            }
        }
        let root = matching[0];
        if !matches!(root.2, 1 | 2) || !matches!(u.5, 4 | 8) {
            return Err(Draft::refused(
                "admission",
                "v50-origin-shape:words".into(),
                None,
                format!("used {u:?} root words={}", root.2),
            ));
        }
        let Some(byte_offset) = u.2.checked_mul(4) else {
            return Err(Draft::refused(
                "admission",
                "v50-origin-shape:offset-overflow".into(),
                None,
                format!("used {u:?} table offset overflow"),
            ));
        };
        origins.push(xenora_shader::PhoenixV50DescriptorOrigin {
            base: root.4,
            byte_offset,
            words: u.5,
        });
        if root.2 == 1 && !compact.contains(&root.4) {
            compact.push(root.4);
        }
    }
    Ok((origins, compact))
}

/// The per-shader translation chain. Runs inside the worker thread;
/// a panic here is caught by the caller and reported as `panic`.
fn translate_one(name: &str, kind: StageKind, code: Vec<u8>, sidecar: Option<Sidecar>) -> Draft {
    match kind {
        StageKind::Vertex | StageKind::Pixel => translate_graphics(name, kind, code, &sidecar),
        StageKind::Compute => match xenora_shader::compile(Architecture::Gfx1030, &code) {
            Ok(compiled) => Draft {
                ok: true,
                boundary: "lift-emit",
                group: "-".into(),
                offset: None,
                fingerprint: sha256_hex("v70.compute-msl-v1", &[compiled.msl.as_bytes()]),
                detail: format!(
                    "msl_bytes={} ir_bytes={} compute_output={:?}",
                    compiled.msl.len(),
                    compiled.ir.len(),
                    compiled.compute_output
                ),
            },
            Err(error) => {
                let (group, offset) = refusal_from_compile_error(&error);
                Draft::refused("lift-emit", group, offset, error.to_string())
            }
        },
        StageKind::Unknown => match xenora_shader::phoenix_v8_native_decode_census(&code) {
            Ok((instructions, branches)) => {
                let fingerprint = match decoded_text(&code) {
                    Ok(text) => sha256_hex("v70.decode-v1", &[text.as_bytes()]),
                    Err(_) => sha256_hex("v70.decode-raw-v1", &[&code]),
                };
                Draft {
                    ok: true,
                    boundary: "decode-only",
                    group: "-".into(),
                    offset: None,
                    fingerprint,
                    detail: format!("instructions={instructions} branches={branches}"),
                }
            }
            Err(error) => {
                let (group, offset) = refusal_from_compile_error(&error);
                Draft::refused("decode-only", group, offset, error.to_string())
            }
        },
    }
}

fn translate_graphics(
    name: &str,
    kind: StageKind,
    raw: Vec<u8>,
    sidecar: &Option<Sidecar>,
) -> Draft {
    let wave32 = sidecar.as_ref().is_some_and(|s| s.wave32);
    let mut code = raw;
    // Census normalization from the previous v70 census: link the VS
    // fetch call to s_nop before extent. Production's V48 path remaps
    // the fetch ABI instead (loader-side, needs the input layout); this
    // patch is an approximation kept for census continuity, and a
    // fetch-call error leaves the code unpatched (previous behaviour).
    if kind == StageKind::Vertex {
        if let Ok(Some(at)) = xenora_shader::phoenix_v48_fetch_call(&code) {
            if at + 4 <= code.len() {
                code[at..at + 4].copy_from_slice(&0xbf80_0000u32.to_le_bytes());
            }
        }
    }
    let ext: Vec<u8> = match xenora_shader::phoenix_v47_graphics_extent(&code) {
        Ok(ext) => ext.to_vec(),
        Err(reason) => return Draft::refused_static("admission", "v47-extent", reason),
    };
    let mut working = ext.clone();
    if let Some(sidecar) = sidecar {
        // Dynamic-descriptor proof on the original stream (production
        // relocation order), then the V58 relocation proof; the V58
        // output becomes the working code for the stage analyses.
        let table_roots: Vec<u8> = sidecar
            .roots
            .iter()
            .filter(|r| matches!(r.0, 3 | 5) && matches!(r.2, 1 | 2))
            .map(|r| r.4)
            .collect();
        let compact_table: Vec<u8> = sidecar
            .roots
            .iter()
            .filter(|r| matches!(r.0, 3 | 5) && r.2 == 1)
            .map(|r| r.4)
            .collect();
        if let Err(reason) =
            xenora_shader::phoenix_v66_dynamic_table_loads(&ext, &table_roots, &compact_table)
        {
            return Draft::refused_static("admission", "v66-dynamic", reason);
        }
        let sampler_roots: Vec<u8> = sidecar
            .roots
            .iter()
            .filter(|r| r.0 == 6 && matches!(r.2, 1 | 2))
            .map(|r| r.4)
            .collect();
        if !sampler_roots.is_empty() {
            let sampler_compact: Vec<u8> = sidecar
                .roots
                .iter()
                .filter(|r| r.0 == 6 && r.2 == 1)
                .map(|r| r.4)
                .collect();
            if let Err(reason) = xenora_shader::phoenix_v66_dynamic_table_loads(
                &ext,
                &sampler_roots,
                &sampler_compact,
            ) {
                return Draft::refused_static("admission", "v66-dynamic-sampler", reason);
            }
        }
        match build_origins(sidecar) {
            Ok((origins, compact)) => {
                match xenora_shader::phoenix_v58_descriptor_origins(&ext, &origins, &compact) {
                    Ok((relocated, _)) => working = relocated,
                    Err(reason) => {
                        return Draft::refused_static("admission", "v58-relocate", reason);
                    }
                }
            }
            Err(draft) => return draft,
        }
    }
    if let Err(reason) = xenora_shader::phoenix_v33b_graphics_code(&working, wave32) {
        return Draft::refused_static("admission", "v33b", reason);
    }
    let allow_descriptors = sidecar
        .as_ref()
        .is_some_and(|s| s.roots.iter().any(|r| matches!(r.0, 3 | 5)));
    // Loader default: dynamic SMEM on unless explicitly disabled.
    let allow_dynamic_smem =
        !std::env::var_os("XENORA_PHOENIX_V66_DYNAMIC_SMEM").is_some_and(|v| v == "0");
    if let Err(reason) =
        xenora_shader::phoenix_v66_stage_pointers(&working, allow_descriptors, allow_dynamic_smem)
    {
        if reason == "V66 dynamic SMEM base is a derived pointer, not an entry root"
            && std::env::var_os("V70_PRODUCER_REPORT").is_some()
        {
            let mut prod_kinds = BTreeMap::new();
            let mut consumer_kinds = BTreeMap::new();
            producer_report(&working, &mut prod_kinds, name, &mut consumer_kinds);
            for (k, v) in &prod_kinds {
                println!("[PROD] {v}x {k}");
            }
            for (k, v) in &consumer_kinds {
                println!("[CONSUMER] {v}x {k}");
            }
        }
        return Draft::refused_static("admission", "v66-stage-pointers", reason);
    }
    let v64_dynamic =
        std::env::var_os("XENORA_PHOENIX_V64_NATIVE_TABLES").is_some_and(|v| v == "1");
    if let Err(reason) = xenora_shader::phoenix_v65_descriptor_contract(&working, v64_dynamic) {
        return Draft::refused_static("admission", "v65-descriptor", reason);
    }
    if let Err(reason) = xenora_shader::phoenix_v60_indexed_resources(&working) {
        return Draft::refused_static("admission", "v60-indexed", reason);
    }
    if let Err(reason) = xenora_shader::phoenix_v46_sample_pairs(&working) {
        return Draft::refused_static("admission", "v46-sample-pairs", reason);
    }
    if let Err(reason) = xenora_shader::phoenix_v70_load_resources(&working) {
        return Draft::refused_static("admission", "v70-load-resources", reason);
    }
    match decoded_text(&working) {
        Ok(text) => Draft {
            ok: true,
            boundary: "admission",
            group: "-".into(),
            offset: None,
            fingerprint: sha256_hex("v70.graphics-decoded-v1", &[text.as_bytes()]),
            detail: format!(
                "working_bytes={} instructions={}",
                working.len(),
                text.lines().count()
            ),
        },
        Err(error) => {
            let (group, offset) = refusal_from_compile_error(&CompileError::Decode(error));
            Draft::refused("admission", group, offset, error.to_string())
        }
    }
}

fn panic_detail(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        sanitize(s)
    } else if let Some(s) = payload.downcast_ref::<String>() {
        sanitize(s)
    } else {
        "<non-string panic payload>".to_string()
    }
}

/// Sweep one capture directory. Panics (test failure, loud) only on
/// harness misuse: unreadable directory or a directory with no `.rdna`
/// files. Per-shader failures of every kind are rows, never panics.
fn sweep(dir: &str, timeout: Duration, limit: Option<usize>) -> Vec<Row> {
    let entries = std::fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("V70_CAPTURE_DIR {dir:?} is not readable: {e}"));
    let mut paths: Vec<std::path::PathBuf> = entries
        .filter_map(|entry| {
            let entry = entry.ok()?;
            let path = entry.path();
            let is_rdna = path
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("rdna"));
            let is_file = entry.file_type().is_ok_and(|t| t.is_file());
            (is_rdna && is_file).then_some(path)
        })
        .collect();
    paths.sort();
    if let Some(limit) = limit {
        paths.truncate(limit);
    }
    assert!(
        !paths.is_empty(),
        "V70_CAPTURE_DIR {dir:?} contains no .rdna shader captures"
    );
    println!("[V70] dir={dir} shaders={}", paths.len());
    let mut rows = Vec::with_capacity(paths.len());
    for path in &paths {
        let name = path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        let started = Instant::now();
        let code = match std::fs::read(path) {
            Ok(code) => code,
            Err(error) => {
                rows.push(Row {
                    name,
                    stage: "UNKNOWN".into(),
                    outcome: Outcome::Refused,
                    boundary: "none".into(),
                    group: "read-error".into(),
                    offset: None,
                    fingerprint: "-".into(),
                    bytes: 0,
                    elapsed_ms: 0,
                    detail: sanitize(&error.to_string()),
                });
                continue;
            }
        };
        let bytes = code.len();
        let sidecar = std::fs::read_to_string(path.with_extension("txt"))
            .ok()
            .map(|text| parse_sidecar(&text));
        let kind = classify(&name, &sidecar);
        let stage = kind.label().to_string();
        let (tx, rx) = mpsc::channel::<Result<Draft, Box<dyn std::any::Any + Send>>>();
        let thread_name = name.clone();
        let spawned = std::thread::Builder::new()
            .name("v70-census".into())
            .spawn(move || {
                let result = catch_unwind(AssertUnwindSafe(|| {
                    translate_one(&thread_name, kind, code, sidecar)
                }));
                let _ = tx.send(result);
            });
        let row = match spawned {
            Err(error) => Row {
                name,
                stage,
                outcome: Outcome::Panic,
                boundary: "none".into(),
                group: "panic:spawn".into(),
                offset: None,
                fingerprint: "-".into(),
                bytes,
                elapsed_ms: started.elapsed().as_millis(),
                detail: sanitize(&format!("worker spawn failed: {error}")),
            },
            Ok(_) => match rx.recv_timeout(timeout) {
                Ok(Ok(draft)) => Row {
                    name,
                    stage,
                    outcome: if draft.ok {
                        Outcome::Ok
                    } else {
                        Outcome::Refused
                    },
                    boundary: draft.boundary.to_string(),
                    group: draft.group,
                    offset: draft.offset,
                    fingerprint: draft.fingerprint,
                    bytes,
                    elapsed_ms: started.elapsed().as_millis(),
                    detail: draft.detail,
                },
                Ok(Err(payload)) => Row {
                    name,
                    stage,
                    outcome: Outcome::Panic,
                    boundary: "none".into(),
                    group: "panic".into(),
                    offset: None,
                    fingerprint: "-".into(),
                    bytes,
                    elapsed_ms: started.elapsed().as_millis(),
                    detail: panic_detail(payload.as_ref()),
                },
                Err(mpsc::RecvTimeoutError::Timeout) => Row {
                    name,
                    stage,
                    outcome: Outcome::TimeoutIsh,
                    boundary: "none".into(),
                    group: "timeout".into(),
                    offset: None,
                    fingerprint: "-".into(),
                    bytes,
                    elapsed_ms: timeout.as_millis(),
                    // The worker thread was abandoned, not cancelled: it
                    // may still be running (and contending) in the
                    // background for the rest of the sweep.
                    detail: format!(
                        "exceeded {}ms soft budget; worker abandoned, not cancelled",
                        timeout.as_millis()
                    ),
                },
                Err(mpsc::RecvTimeoutError::Disconnected) => Row {
                    name,
                    stage,
                    outcome: Outcome::Panic,
                    boundary: "none".into(),
                    group: "panic:disconnected".into(),
                    offset: None,
                    fingerprint: "-".into(),
                    bytes,
                    elapsed_ms: started.elapsed().as_millis(),
                    detail: "worker channel disconnected without a result".into(),
                },
            },
        };
        println!(
            "[V70] {} stage={} outcome={} boundary={} group={} offset={} fp={} bytes={} ms={}",
            row.name,
            row.stage,
            row.outcome.as_str(),
            row.boundary,
            row.group,
            row.offset
                .map(|o| format!("0x{o:x}"))
                .unwrap_or_else(|| "-".into()),
            row.fingerprint,
            row.bytes,
            row.elapsed_ms
        );
        rows.push(row);
    }
    rows
}

fn print_summary(label: &str, rows: &[Row]) {
    let mut by_outcome = BTreeMap::<&str, usize>::new();
    let mut by_boundary = BTreeMap::<&str, usize>::new();
    let mut groups = BTreeMap::<String, usize>::new();
    println!("[V70-SUMMARY] {label} total={}", rows.len());
    for row in rows {
        *by_outcome.entry(row.outcome.as_str()).or_default() += 1;
        *by_boundary.entry(row.boundary.as_str()).or_default() += 1;
        if row.outcome != Outcome::Ok {
            *groups.entry(row.group.clone()).or_default() += 1;
        }
    }
    for (outcome, count) in &by_outcome {
        println!("[V70-COUNT] outcome={outcome} count={count}");
    }
    for (boundary, count) in &by_boundary {
        println!("[V70-COUNT] boundary={boundary} count={count}");
    }
    let mut ranked: Vec<_> = groups.iter().collect();
    ranked.sort_by(|a, b| b.1.cmp(a.1).then_with(|| a.0.cmp(b.0)));
    for (group, count) in ranked.iter().take(25) {
        println!("[V70-TOP] {count}x {group}");
    }
    for row in rows.iter().filter(|r| r.outcome == Outcome::Panic) {
        println!(
            "[V70-PANIC] {} group={} detail={}",
            row.name, row.group, row.detail
        );
    }
    for row in rows.iter().filter(|r| r.outcome == Outcome::TimeoutIsh) {
        println!("[V70-TIMEOUT] {} ms={}", row.name, row.elapsed_ms);
    }
}

fn write_tsv(path: &str, rows: &[Row]) {
    let mut text = String::from(TSV_HEADER);
    text.push('\n');
    for row in rows {
        text.push_str(&format!(
            "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\n",
            row.name,
            row.stage,
            row.outcome.as_str(),
            row.boundary,
            row.group,
            row.offset
                .map(|o| format!("0x{o:x}"))
                .unwrap_or_else(|| "-".into()),
            row.fingerprint,
            row.bytes,
            row.elapsed_ms,
            row.detail
        ));
    }
    match std::fs::write(path, text) {
        Ok(()) => println!("[V70] wrote {} rows to {path}", rows.len()),
        Err(error) => eprintln!("[V70-WARN] could not write V70_OUTPUT_TSV {path:?}: {error}"),
    }
}

/// Parse a baseline TSV produced by an earlier sweep. Malformed lines are
/// counted and skipped loudly; only the header is fatal.
fn parse_tsv(path: &str) -> Vec<Row> {
    let text = std::fs::read_to_string(path)
        .unwrap_or_else(|e| panic!("V70_BASELINE_TSV {path:?} is not readable: {e}"));
    let mut lines = text.lines();
    let header = lines.next().unwrap_or_default();
    assert_eq!(
        header, TSV_HEADER,
        "V70_BASELINE_TSV {path:?} header does not match the TSV contract"
    );
    let mut rows = Vec::new();
    let mut skipped = 0usize;
    for line in lines {
        if line.is_empty() {
            continue;
        }
        let cols: Vec<&str> = line.split('\t').collect();
        let parsed = (cols.len() == 10).then(|| {
            let outcome = Outcome::parse(cols[2])?;
            let offset = if cols[5] == "-" {
                Some(None)
            } else {
                Some(usize::from_str_radix(cols[5].strip_prefix("0x")?, 16).ok())
            }?;
            Some(Row {
                name: cols[0].to_string(),
                stage: cols[1].to_string(),
                outcome,
                boundary: cols[3].to_string(),
                group: cols[4].to_string(),
                offset,
                fingerprint: cols[6].to_string(),
                bytes: cols[7].parse().ok()?,
                elapsed_ms: cols[8].parse().ok()?,
                detail: cols[9].to_string(),
            })
        });
        match parsed.flatten() {
            Some(row) => rows.push(row),
            None => {
                skipped += 1;
                eprintln!("[V70-WARN] skipping malformed baseline TSV line: {line}");
            }
        }
    }
    if skipped > 0 {
        eprintln!("[V70-WARN] skipped {skipped} malformed baseline TSV lines in {path:?}");
    }
    rows
}

/// Diff baseline vs current rows keyed by file name.
fn compare(base: &[Row], current: &[Row]) {
    let base_by_name: BTreeMap<&str, &Row> = base.iter().map(|r| (r.name.as_str(), r)).collect();
    let current_by_name: BTreeMap<&str, &Row> =
        current.iter().map(|r| (r.name.as_str(), r)).collect();
    let cap: usize = std::env::var("V70_COMPARE_LIST_MAX")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(20);
    let mut groups: BTreeMap<&str, Vec<String>> = BTreeMap::new();
    let mut transitions: BTreeMap<(String, String), usize> = BTreeMap::new();
    for (name, cur) in &current_by_name {
        match base_by_name.get(name) {
            Some(prev) => {
                *transitions
                    .entry((
                        prev.outcome.as_str().to_string(),
                        cur.outcome.as_str().to_string(),
                    ))
                    .or_default() += 1;
                let bucket = match (prev.outcome, cur.outcome) {
                    (Outcome::Ok, Outcome::Ok) if prev.fingerprint == cur.fingerprint => {
                        "unchanged"
                    }
                    (Outcome::Ok, Outcome::Ok) => "output-changed",
                    (Outcome::Ok, _) => "REGRESSIONS",
                    (_, Outcome::Ok) => "newly-translated",
                    _ if prev.group == cur.group && prev.boundary == cur.boundary => "unchanged",
                    _ => "other-reason-now",
                };
                groups.entry(bucket).or_default().push((*name).to_string());
            }
            None => groups
                .entry("only-in-current")
                .or_default()
                .push((*name).to_string()),
        }
    }
    for name in base_by_name.keys() {
        if !current_by_name.contains_key(name) {
            groups
                .entry("only-in-baseline")
                .or_default()
                .push((*name).to_string());
        }
    }
    println!(
        "[V70-COMPARE] baseline={} current={}",
        base.len(),
        current.len()
    );
    for ((from, to), count) in &transitions {
        println!("[V70-TRANSITION] {from} -> {to} count={count}");
    }
    for bucket in [
        "newly-translated",
        "REGRESSIONS",
        "output-changed",
        "other-reason-now",
        "only-in-current",
        "only-in-baseline",
        "unchanged",
    ] {
        let members = groups.get(bucket).cloned().unwrap_or_default();
        println!("[V70-DIFF] {bucket} count={}", members.len());
        for member in members.iter().take(cap) {
            println!("[V70-DIFF-MEMBER] {bucket} {member}");
        }
        if members.len() > cap {
            println!(
                "[V70-DIFF-MEMBER] {bucket} ... and {} more (V70_COMPARE_LIST_MAX={cap})",
                members.len() - cap
            );
        }
    }
}

fn env_usize(name: &str) -> Option<usize> {
    std::env::var(name).ok().map(|v| {
        v.parse::<usize>()
            .unwrap_or_else(|_| panic!("{name}={v:?} is not a usize"))
    })
}

#[test]
#[ignore = "requires a local shader capture directory (V70_CAPTURE_DIR)"]
fn v70_offline_census() {
    let Some(dir) = std::env::var_os("V70_CAPTURE_DIR") else {
        return;
    };
    let dir = dir.to_string_lossy().into_owned();
    // The lifter/gate read this switch (see the file header).
    unsafe {
        std::env::set_var("XENORA_PHOENIX_V63_INTERP_M0", "1");
    }
    let timeout_ms = env_usize("V70_TIMEOUT_MS").unwrap_or(5000);
    let timeout = Duration::from_millis(timeout_ms.max(1) as u64);
    let limit = env_usize("V70_LIMIT");

    if let Some(baseline_dir) = std::env::var_os("V70_BASELINE_DIR") {
        let baseline_dir = baseline_dir.to_string_lossy().into_owned();
        let base = sweep(&baseline_dir, timeout, limit);
        print_summary("baseline", &base);
        let current = sweep(&dir, timeout, limit);
        print_summary("current", &current);
        if let Some(tsv) = std::env::var_os("V70_OUTPUT_TSV") {
            write_tsv(&tsv.to_string_lossy(), &current);
        }
        compare(&base, &current);
    } else if let Some(baseline_tsv) = std::env::var_os("V70_BASELINE_TSV") {
        let base = parse_tsv(&baseline_tsv.to_string_lossy());
        let current = sweep(&dir, timeout, limit);
        print_summary("current", &current);
        if let Some(tsv) = std::env::var_os("V70_OUTPUT_TSV") {
            write_tsv(&tsv.to_string_lossy(), &current);
        }
        compare(&base, &current);
    } else {
        let rows = sweep(&dir, timeout, limit);
        print_summary("current", &rows);
        if let Some(tsv) = std::env::var_os("V70_OUTPUT_TSV") {
            write_tsv(&tsv.to_string_lossy(), &rows);
        }
    }
}

/// Pre-existing producer-site report, retained from the previous census
/// behind `V70_PRODUCER_REPORT=1`: for each dynamic SMEM load whose base
/// is a derived pointer, print the SGPR write history and first consumer.
fn producer_report(
    ext: &[u8],
    kinds: &mut BTreeMap<String, usize>,
    name: &str,
    consumers: &mut BTreeMap<String, usize>,
) {
    let Ok(dec) = xenora_decoder::decode(Architecture::Gfx1030, ext) else {
        return;
    };
    let mut hist: [Vec<String>; 256] = std::array::from_fn(|_| Vec::new());
    let mut shown = 0;
    for (idx, d) in dec.iter().enumerate() {
        if let Instruction::NativeScalarPointerLoadReg {
            base,
            dst,
            soffset,
            offset,
            dwords,
        } = d.instruction
        {
            let mut consumer = "none".to_string();
            for c in &dec[idx + 1..] {
                let hit = match c.instruction {
                    Instruction::ScalarBufferLoad { resource, .. } if resource == dst => {
                        Some("s_buffer_load(CBV)")
                    }
                    Instruction::BufferLoad { resource, .. } if resource == dst => {
                        Some("buffer_load(CBV-quad)")
                    }
                    Instruction::ImageSampleLz { sampler, .. }
                    | Instruction::ImageSampleL { sampler, .. }
                        if sampler == dst =>
                    {
                        Some("image sampler")
                    }
                    Instruction::NativeImageSample2d { sampler, .. } if sampler == dst => {
                        Some("image sampler")
                    }
                    Instruction::ImageSampleLz { resource, .. }
                    | Instruction::ImageSampleL { resource, .. }
                    | Instruction::NativeImageSample2d { resource, .. }
                        if resource == dst =>
                    {
                        Some("image resource")
                    }
                    _ => None,
                };
                if let Some(h) = hit {
                    consumer = h.to_string();
                    break;
                }
                let uses = |src: xenora_decoder::VectorSource| matches!(src, xenora_decoder::VectorSource::Scalar(r) if r >= dst && r < dst + dwords);
                let data_use = match c.instruction {
                    Instruction::VectorUnary { src, .. } => uses(src),
                    Instruction::MoveB32 { src, .. } => uses(src),
                    Instruction::VectorAlu { src0, .. } => uses(src0),
                    _ => false,
                };
                if data_use {
                    consumer = "scalar-data".to_string();
                    break;
                }
            }
            *consumers
                .entry(format!("{consumer} dwords={dwords}"))
                .or_default() += 1;
            let b = base as usize;
            let lo = hist[b].last().cloned().unwrap_or_else(|| "entry".into());
            let hi = hist[b + 1]
                .last()
                .cloned()
                .unwrap_or_else(|| "entry".into());
            let key = format!("lo={} hi={}", summarize(&lo), summarize(&hi));
            *kinds.entry(key).or_default() += 1;
            if shown < 40 {
                shown += 1;
                println!(
                    "[PROD-SITE] {name} @{:#x} base=s{b} dst=s{dst}x{dwords} soff=s{soffset} imm={offset}\n  lo-hist: {}\n  hi-hist: {}",
                    d.offset,
                    hist[b].join(" | "),
                    hist[b + 1].join(" | ")
                );
            }
        }
        if let Some((dst, n)) = classify_write(d.instruction) {
            for r in dst as usize..(dst as usize + n as usize).min(256) {
                hist[r].push(format!("@{:#x} {:?}", d.offset, d.instruction));
            }
        }
    }
}

fn summarize(s: &str) -> String {
    let t = s.split('@').nth(1).unwrap_or(s);
    let t = t.trim();
    let cut = t.find(|c| c == '{' || c == ',').unwrap_or(t.len().min(48));
    t[..cut.min(t.len())].to_string()
}

fn classify_write(ins: Instruction) -> Option<(u8, u8)> {
    use Instruction::*;
    Some(match ins {
        ScalarPointerLoad { dst, dwords, .. }
        | NativeScalarPointerLoadReg { dst, dwords, .. }
        | ScalarBufferLoad { dst, dwords, .. } => (dst, dwords),
        NativeMaskPair { dst, .. } | NativeMaskLogic { dst, .. } => (dst, 2),
        NativeReadLane { dst, .. }
        | ScalarUnary { dst, .. }
        | ScalarAlu { dst, .. }
        | ScalarImmediate { dst, .. } => (dst, 1),
        VectorCarryVop3 { sdst, .. }
        | VectorCompareVop3 { sdst, .. }
        | VectorCompareVop3Pair { sdst, .. } => (sdst, 2),
        _ => return None,
    })
}
