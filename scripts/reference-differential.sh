#!/bin/bash
# SPDX-License-Identifier: GPL-3.0-or-later
#
# Enforceable differential gate between the production gfx1030 decode/lift and
# the independent CPU reference (`xenora-ref`).
#
# For every shader fixture in fixtures/rdna2 the generated harness:
#   1. decodes with the production decoder and with xenora-ref,
#   2. compares offsets, byte lengths, instruction kinds and operands through
#      the production-to-reference mapping that already lives in
#      crates/decoder/tests/gfx1030.rs (included read-only), and
#   3. optionally (-g/--gpu) compiles with xenora-shader, executes the kernel on
#      Metal and compares the lane results with xenora-ref::execute, which is
#      where EXEC-mask and flag semantics show up end to end.
#
# A disagreement makes the script exit nonzero. The harness is generated in a
# temporary directory; this script is the only file it adds to the repository.
#
# Usage:
#   scripts/reference-differential.sh [--json] [--dry-run] [--gpu] [--decode-only]
#                                     [--fixture NAME]... [--keep] [--no-build]
#
# Exit codes: 0 all checked layers agree, 1 a disagreement, 2 usage or setup.

set -euo pipefail

repo_root=$(cd "$(dirname "$0")/.." && pwd)
fixture_dir="$repo_root/fixtures/rdna2"
test_file="$repo_root/crates/decoder/tests/gfx1030.rs"

json=0
dry_run=0
want_gpu=0
decode_only=0
keep=0
do_build=1
declare -a selected=()

usage() {
    cat <<'EOF'
Usage: reference-differential.sh [--json] [--dry-run] [--gpu] [--decode-only]
                                 [--fixture NAME]... [--keep] [--no-build]

  --json           machine-readable table and summary (or fixture list with --dry-run)
  --dry-run, -n    list the selected fixtures without building or compiling
  --gpu, -g        compile with xenora-shader, run on Metal, and compare lane
                   results with xenora-ref::execute (covers EXEC-mask semantics)
  --decode-only    stop after the decode differential; do not build the lift
  --fixture NAME   run only this fixture (repeatable; .bin optional)
  --keep           keep the generated harness directory under target/
  --no-build       skip the workspace cargo build before generating the harness

The decode differential always runs. It compares instruction offsets, lengths,
kinds and operands between the production decoder and xenora-ref. Any
disagreement exits nonzero.
EOF
}

while [[ $# -gt 0 ]]; do
    case "$1" in
        --json) json=1 ;;
        --dry-run|-n) dry_run=1 ;;
        --gpu|-g) want_gpu=1 ;;
        --decode-only) decode_only=1 ;;
        --keep) keep=1 ;;
        --no-build) do_build=0 ;;
        --fixture)
            [[ $# -ge 2 ]] || { echo "reference-differential: --fixture needs a name" >&2; exit 2; }
            selected+=("$2")
            shift
            ;;
        --fixture=*) selected+=("${1#--fixture=}") ;;
        -h|--help) usage; exit 0 ;;
        *) echo "reference-differential: unknown argument: $1" >&2; usage >&2; exit 2 ;;
    esac
    shift
done

if [[ $decode_only -eq 1 && $want_gpu -eq 1 ]]; then
    echo "reference-differential: --gpu needs the production lift; drop --decode-only" >&2
    exit 2
fi

[[ -d "$fixture_dir" ]] || { echo "reference-differential: missing $fixture_dir" >&2; exit 2; }
[[ -f "$test_file" ]] || { echo "reference-differential: missing $test_file" >&2; exit 2; }

# Sorted fixture list, optionally narrowed with --fixture NAME.
fixtures=()
while IFS= read -r path; do
    fixtures+=("$path")
done < <(find "$fixture_dir" -maxdepth 1 -type f -name '*.bin' | sort)
[[ ${#fixtures[@]} -gt 0 ]] || { echo "reference-differential: no .bin fixtures" >&2; exit 2; }

if [[ ${#selected[@]} -gt 0 ]]; then
    declare -a filtered=()
    for name in "${selected[@]}"; do
        [[ "$name" == *.bin ]] || name="$name.bin"
        path="$fixture_dir/$name"
        [[ -f "$path" ]] || { echo "reference-differential: no fixture $name" >&2; exit 2; }
        filtered+=("$path")
    done
    fixtures=("${filtered[@]}")
fi

if [[ $dry_run -eq 1 ]]; then
    if [[ $json -eq 1 ]]; then
        printf '{"fixtures":['
        first=1
        for path in "${fixtures[@]}"; do
            [[ $first -eq 1 ]] || printf ','
            first=0
            printf '"%s"' "$(basename "$path")"
        done
        printf '],"count":%d,"gpu":%s}\n' "${#fixtures[@]}" "$([[ $want_gpu -eq 1 ]] && echo true || echo false)"
    else
        echo "reference-differential: dry run (no build, no compilation)"
        echo "fixtures (${#fixtures[@]}):"
        for path in "${fixtures[@]}"; do
            echo "  fixtures/rdna2/$(basename "$path")"
        done
        echo "gpu execution: $([[ $want_gpu -eq 1 ]] && echo requested || echo off)"
    fi
    exit 0
fi

command -v cargo >/dev/null || { echo "reference-differential: cargo not found" >&2; exit 2; }

harness_parent="$repo_root/target/reference-differential"
mkdir -p "$harness_parent"
harness_dir=$(mktemp -d "$harness_parent/harness.XXXXXX")
cleanup() {
    if [[ $keep -eq 0 ]]; then rm -rf "$harness_dir"; fi
}
trap cleanup EXIT

if [[ $do_build -eq 1 ]]; then
    declare -a build_packages=(-p xenora-ref)
    if [[ $decode_only -eq 0 ]]; then build_packages+=(-p xenora-shader); fi
    if [[ $want_gpu -eq 1 && $decode_only -eq 0 ]]; then build_packages+=(-p xenora-metal); fi
    cargo build --quiet --release "${build_packages[@]}" \
        --manifest-path "$repo_root/Cargo.toml"
fi

# Rust string escaping for the one path we embed (quotes and backslashes only).
escape_rust() { printf '%s' "$1" | sed 's/\\/\\\\/g; s/"/\\"/g'; }

gpu_feature='"lift"'
if [[ $want_gpu -eq 1 ]]; then gpu_feature='"lift", "dep:xenora-metal"'; fi

{
    cat <<EOF
[package]
name = "reference-differential-harness"
version = "0.0.0"
edition = "2024"
publish = false

[workspace]

[[bin]]
name = "reference-differential-harness"
path = "main.rs"

[features]
lift = ["dep:xenora-shader"]
gpu = [$gpu_feature]

[dependencies]
xenora-decoder = { path = "$(escape_rust "$repo_root")/crates/decoder" }
xenora-isa = { path = "$(escape_rust "$repo_root")/crates/isa" }
xenora-ref = { path = "$(escape_rust "$repo_root")/crates/ref" }
xenora-shader = { path = "$(escape_rust "$repo_root")/crates/shader", optional = true }
EOF
    if [[ $want_gpu -eq 1 ]]; then
        cat <<EOF
xenora-metal = { path = "$(escape_rust "$repo_root")/crates/metal", optional = true }
EOF
    fi
} > "$harness_dir/Cargo.toml"

cat > "$harness_dir/main.rs" <<'RUST'
#![allow(dead_code, unused_imports, unused_variables, unused_mut, clippy::all)]

// Reuse the existing production-to-reference instruction mapping instead of
// duplicating a 1500-line match. The module is included read-only; its own
// test functions are compiled but never run.
mod fixture_oracle {
    include!(r#"__TEST_FILE__"#);

    pub fn map(instruction: xenora_decoder::Instruction) -> xenora_ref::Op {
        reference_op(instruction)
    }
}

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};

struct Row {
    fixture: String,
    agrees: bool,
    first_difference: Option<String>,
    decode: &'static str,
    lift: &'static str,
    execution: &'static str,
}

fn json_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

fn input_words() -> Vec<u32> {
    // Deterministic xorshift32 data for 64 lanes (two Wave32 waves).
    let mut state = 0x1234_5678u32;
    (0..64)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            state
        })
        .collect()
}

/// Map one production instruction, containing the mapping's panic for forms the
/// reference does not model. The temporary no-op hook keeps an expected panic
/// out of the gate's stderr; the previous hook is restored immediately.
fn map_quiet(instruction: xenora_decoder::Instruction) -> Result<xenora_ref::Op, ()> {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(|_| {}));
    let mapped = catch_unwind(AssertUnwindSafe(|| fixture_oracle::map(instruction)));
    std::panic::set_hook(previous);
    mapped.map_err(|_| ())
}

fn compare_decode(bytes: &[u8]) -> Result<(), String> {
    let production = xenora_decoder::decode(xenora_decoder::Architecture::Gfx1030, bytes);
    let reference = xenora_ref::decode(bytes);
    match (production, reference) {
        (Err(p), Err(r)) => {
            if p.offset == r.offset {
                Ok(())
            } else {
                Err(format!(
                    "both rejected, but production at {} and reference at {} ({})",
                    p.offset, r.offset, r.detail
                ))
            }
        }
        (Ok(p), Ok(r)) => {
            if p.len() != r.len() {
                return Err(format!(
                    "instruction count: production {} vs reference {}",
                    p.len(),
                    r.len()
                ));
            }
            for (index, (prod, reference)) in p.iter().zip(r.iter()).enumerate() {
                if prod.offset != reference.offset
                    || usize::from(prod.byte_len) != reference.byte_len
                {
                    return Err(format!(
                        "instruction {index}: production offset {} length {} vs reference offset {} length {}",
                        prod.offset, prod.byte_len, reference.offset, reference.byte_len
                    ));
                }
                match map_quiet(prod.instruction) {
                    Ok(op) if op == reference.op => {}
                    Ok(op) => {
                        return Err(format!(
                            "instruction {index} at {}: production {:?} -> reference-side {:?}, but reference decoded {:?}",
                            prod.offset, prod.instruction, op, reference.op
                        ));
                    }
                    Err(_) => {
                        return Err(format!(
                            "instruction {index} at {}: production {:?} has no reference mapping",
                            prod.offset, prod.instruction
                        ));
                    }
                }
            }
            Ok(())
        }
        (Ok(p), Err(r)) => Err(format!(
            "production decoded {} instructions, reference rejected at {}: {}",
            p.len(),
            r.offset,
            r.detail
        )),
        (Err(p), Ok(r)) => Err(format!(
            "production rejected at {} ({:?}), reference decoded {} instructions",
            p.offset,
            p.kind,
            r.len()
        )),
    }
}

#[cfg(feature = "gpu")]
fn run_gpu(
    context: &xenora_metal::NativeCompute,
    compiled: &xenora_shader::CompiledShader,
    input: &[u32],
) -> Result<Vec<u32>, String> {
    use xenora_shader::ComputeOutputMemory;
    let entry = xenora_shader::ENTRY_POINT;
    let result = match compiled.compute_output {
        Some(ComputeOutputMemory::LaneLocal) => context.run_words(&compiled.msl, entry, input),
        Some(ComputeOutputMemory::SharedIndexed) => {
            context.run_words_zeroed(&compiled.msl, entry, input)
        }
        Some(ComputeOutputMemory::FlatAperture) => {
            context.run_words_flat(&compiled.msl, entry, input)
        }
        None => return Err("graphics pipeline has no compute output contract".into()),
    };
    result.map_err(|error| error.to_string())
}

#[cfg(feature = "gpu")]
type GpuContext = xenora_metal::NativeCompute;
#[cfg(not(feature = "gpu"))]
type GpuContext = ();

#[cfg(feature = "lift")]
fn check_lift(
    bytes: &[u8],
    input: &[u32],
    want_gpu: bool,
    gpu: Option<&GpuContext>,
    row: &mut Row,
) {
    let compiled = xenora_shader::compile(xenora_decoder::Architecture::Gfx1030, bytes);
    let reference_execution = xenora_ref::execute(bytes, input);
    row.lift = match &compiled {
        Ok(compiled) => {
            if compiled.compute_output.is_some() {
                "compiled (compute)"
            } else {
                "compiled (graphics)"
            }
        }
        Err(_) => "rejected",
    };
    if !want_gpu {
        return;
    }
    match (&compiled, &reference_execution) {
        (Ok(compiled), Ok(expected)) => {
            #[cfg(feature = "gpu")]
            match gpu {
                Some(context) => match run_gpu(context, compiled, input) {
                    Ok(actual) if &actual == expected => row.execution = "agree",
                    Ok(actual) => {
                        row.execution = "disagree";
                        row.agrees = false;
                        let index = actual
                            .iter()
                            .zip(expected.iter())
                            .position(|(a, b)| a != b)
                            .unwrap_or(actual.len().min(expected.len()));
                        let first = format!(
                            "execution word {index}: GPU {:?} vs reference {:?}",
                            actual.get(index),
                            expected.get(index)
                        );
                        row.first_difference.get_or_insert(first);
                    }
                    Err(error) => {
                        row.execution = "error";
                        row.agrees = false;
                        row.first_difference
                            .get_or_insert(format!("GPU execution failed: {error}"));
                    }
                },
                None => row.execution = "unavailable",
            }
            #[cfg(not(feature = "gpu"))]
            {
                let _ = (compiled, expected, gpu);
                row.execution = "unavailable";
            }
        }
        (Ok(_), Err(error)) => {
            row.execution = "skipped (reference rejected)";
            row.first_difference.get_or_insert(format!(
                "note: lift accepted but reference execution rejected at {}: {}",
                error.offset, error.detail
            ));
        }
        (Err(_), Ok(_)) => {
            row.execution = "skipped (lift rejected)";
            row.first_difference.get_or_insert(
                "note: reference execution succeeded but the production lift rejected"
                    .to_string(),
            );
        }
        (Err(_), Err(_)) => row.execution = "skipped (both rejected)",
    }
}

fn main() {
    let mut json = false;
    let mut want_gpu = false;
    let mut explicit = Vec::new();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--json" => json = true,
            "--gpu" => want_gpu = true,
            "--fixture" => explicit.push(PathBuf::from(args.next().expect("fixture path"))),
            other => {
                eprintln!("reference-differential harness: unknown argument {other}");
                std::process::exit(2);
            }
        }
    }

    let fixtures: Vec<PathBuf> = if explicit.is_empty() {
        let dir = std::env::var("REFERENCE_FIXTURE_DIR").expect("REFERENCE_FIXTURE_DIR");
        let mut paths: Vec<_> = std::fs::read_dir(&dir)
            .expect("fixture directory")
            .filter_map(|entry| {
                let path = entry.ok()?.path();
                (path.extension()? == "bin").then_some(path)
            })
            .collect();
        paths.sort();
        paths
    } else {
        explicit
    };

    let input = input_words();

    #[cfg(all(feature = "lift", feature = "gpu"))]
    let gpu_context = if want_gpu {
        match xenora_metal::NativeCompute::new() {
            Ok(context) => Some(context),
            Err(error) => {
                eprintln!("reference-differential: Metal device unavailable: {error}");
                None
            }
        }
    } else {
        None
    };
    #[cfg(not(all(feature = "lift", feature = "gpu")))]
    let gpu_context: Option<GpuContext> = None;

    let mut rows = Vec::new();
    for path in &fixtures {
        let name = path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        let bytes = std::fs::read(path).expect("fixture");
        let mut row = Row {
            fixture: name,
            agrees: true,
            first_difference: None,
            decode: "agree",
            lift: "not run",
            execution: if want_gpu { "not run" } else { "skipped" },
        };

        match compare_decode(&bytes) {
            Ok(()) => row.decode = "agree",
            Err(difference) => {
                row.decode = "disagree";
                row.agrees = false;
                row.first_difference.get_or_insert(difference);
            }
        }

        #[cfg(feature = "lift")]
        check_lift(&bytes, &input, want_gpu, gpu_context.as_ref(), &mut row);
        #[cfg(not(feature = "lift"))]
        {
            row.lift = "not built";
            row.execution = "skipped (lift not built)";
        }
        rows.push(row);
    }

    let agreed = rows.iter().filter(|row| row.agrees).count();
    let disagreed = rows.len() - agreed;
    let executed = rows
        .iter()
        .filter(|row| row.execution == "agree")
        .count();
    let lift_ok = rows
        .iter()
        .filter(|row| row.lift.starts_with("compiled"))
        .count();

    if json {
        println!("{{\"fixtures\":[");
        for (index, row) in rows.iter().enumerate() {
            let difference = match &row.first_difference {
                Some(text) => format!("\"{}\"", json_escape(text)),
                None => "null".to_string(),
            };
            println!(
                "  {{\"fixture\":\"{}\",\"agrees\":{},\"first_difference\":{},\"decode\":\"{}\",\"lift\":\"{}\",\"execution\":\"{}\"}}{}",
                json_escape(&row.fixture),
                row.agrees,
                difference,
                row.decode,
                row.lift,
                row.execution,
                if index + 1 == rows.len() { "" } else { "," }
            );
        }
        let summary = format!(
            "{{\"fixtures\":{},\"agree\":{},\"disagree\":{},\"lifted\":{},\"executed\":{},\"gpu_requested\":{}}}",
            rows.len(),
            agreed,
            disagreed,
            lift_ok,
            executed,
            want_gpu
        );
        println!("],\"summary\":{summary}}}");
    } else {
        println!("{:<38} {:<6} {}", "fixture", "agrees", "first difference");
        for row in &rows {
            let difference = row.first_difference.as_deref().unwrap_or("-");
            println!(
                "{:<38} {:<6} {}",
                row.fixture,
                if row.agrees { "yes" } else { "NO" },
                difference
            );
        }
        println!();
        println!(
            "summary: {} fixtures, {} agree, {} disagree, {} lifted, {} executed{}",
            rows.len(),
            agreed,
            disagreed,
            lift_ok,
            executed,
            if want_gpu {
                ""
            } else {
                " (execution skipped; pass --gpu to compare EXEC-mask results)"
            }
        );
    }

    if disagreed > 0 {
        std::process::exit(1);
    }
}
RUST

python3 - "$harness_dir/main.rs" "$test_file" <<'PY'
import sys
path, test_file = sys.argv[1], sys.argv[2]
if '"#' in test_file:
    sys.exit("reference-differential: test path cannot contain a raw-string terminator")
text = open(path, encoding="utf-8").read()
open(path, "w", encoding="utf-8").write(text.replace("__TEST_FILE__", test_file))
PY

declare -a harness_args=()
if [[ $json -eq 1 ]]; then harness_args+=(--json); fi
if [[ $want_gpu -eq 1 ]]; then harness_args+=(--gpu); fi
for path in "${fixtures[@]}"; do harness_args+=(--fixture "$path"); done

export REFERENCE_FIXTURE_DIR="$fixture_dir"
export CARGO_TARGET_DIR="$harness_parent/build"
declare -a cargo_args=(run --quiet --release --manifest-path "$harness_dir/Cargo.toml")
if [[ $want_gpu -eq 1 ]]; then
    cargo_args+=(--features gpu)
elif [[ $decode_only -eq 0 ]]; then
    cargo_args+=(--features lift)
fi
cargo "${cargo_args[@]}" -- "${harness_args[@]}"
