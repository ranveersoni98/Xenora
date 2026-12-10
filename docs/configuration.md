# Configuration reference (SKYFALL V74.1 audit)

Xenora configuration today is a mix of CLI flags, `XENORA_*` environment
variables (dozens, mostly opt-in Phoenix experiment traces), and compile-time
features. This document records the user-facing surface, precedence, and
effective defaults. It does not remove or rename any existing flag — several
are actively used by Phoenix V72.5.

## Precedence

1. Explicit CLI flag (per-invocation).
2. Environment variable (per-process).
3. Built-in default (below).

`xenora doctor` reports the effective audio selection and validates it;
an invalid `XENORA_AUDIO_OUTPUT` is a FAIL check there and an
invalid-argument error at runtime. Since IRONHEART V1, Doctor also
reports the effective `XENORA_AUDIO_INTERPOLATION` selection (invalid is
likewise a FAIL) and whether `XENORA_SAVE_ROOT`/`XENORA_PROFILE_ROOT`
overrides are present — presence only, never the values, so reports stay
safe to share. Doctor 3.0 host facts additionally include the macOS build
identifier, swap in use, and the raw memory-pressure level (all
informational), plus detected Metal device capabilities (unified memory,
low-power class, raytracing support, argument-buffer tier) queried only
when the device answers the public selector; detection is never reported
as shader execution.

## Audio (stable, user-facing)

| Setting | Values | Default | Notes |
| --- | --- | --- | --- |
| `XENORA_AUDIO_OUTPUT` | unset (automatic), `coreaudio`, `offline` | unset → Core Audio preferred on supported macOS | Automatic open failure falls back to offline capture with `GuestAudioDiagnostics::coreaudio_fallback` set and the failure counted; explicit `coreaudio` failure is an error. Invalid values are errors. |
| `XENORA_AUDIO_INTERPOLATION` | `linear` (default), `cubic` | `linear` | Source-voice sample interpolation in the mixer. |

## Storage and profiles (stable)

| Setting | Purpose |
| --- | --- |
| `XENORA_SAVE_ROOT`, `XENORA_PROFILE_ROOT` | Host roots for offline save/profile namespaces used by CLI session commands. |
| `xenora doctor --save-dir/--content/--pe` | One-shot read-only preflight checks (never written to reports). |

## Import generation (stable)

| Setting | Purpose |
| --- | --- |
| `xenora imports generate --csv <missing_imports.csv> [--out <dir>]` | Regenerate import bindings from a CSV import list. |
| `xenora imports generate --csv <missing_imports.csv> [--out <dir>] --check` | Check-only mode (IRONHEART V1): regenerates in memory, exits non-zero when any of the five generated outputs (four sources plus `generated_manifest.csv`) is missing or stale, and writes nothing. `--pe` inputs are rejected in check mode because they have no committed CSV baseline. |

## Diagnostics (opt-in traces)

Dozens of `XENORA_*_TRACE` and experiment toggles (graphics, CRT, heap
layout, clock, IO, and similar) default to off and exist for Phoenix
campaign debugging. They are not a stable public interface: names and
semantics may change between campaigns. `xenora doctor --verbose` reports
toolchain versions but never dumps the environment.

## Build-time (internal)

`XENORA_BUILD_REVISION` / `XENORA_BUILD_DIRTY` are set by
`crates/cli/build.rs` for Doctor reports; they are not user configuration.

## Proposed unified architecture (future campaign, not implemented)

Group the trace toggles under one `XENORA_TRACE` selector with named
categories, keep the stable audio/storage variables above as the only
supported public environment interface, and mirror every stable setting as
a CLI flag for discoverability (`xenora doctor` already prototypes the
reporting side). Renames must ship with aliases for at least one campaign
cycle; no flag may be removed while a Phoenix branch still reads it.
