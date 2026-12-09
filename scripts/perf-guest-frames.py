#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Measure exact-pixel publication for Xenora's authored 4x3 Metal session."""

import argparse
from hashlib import sha256
import json
import math
import os
from pathlib import Path
import platform
import signal
import statistics
import subprocess
import sys
import time


INPUTS = (10, 21, 10)
FRAME_WIDTH = 4
FRAME_HEIGHT = 3
FRAME_RGBA_BYTES = FRAME_WIDTH * FRAME_HEIGHT * 4
FRAME_WIRE_HEADER_BYTES = 1 + 2 * 4
PROFILE_NAMES = {"auto": "Auto", "8gib": "GiB8", "16gib": "GiB16", "24gib": "GiB24"}
PHASES = {
    "worker_input_to_guest_frame_ns": "input_to_present_ns",
    "between_guest_frames_on_worker_ns": "present_to_present_ns",
    "metal_render_and_readback_ns": "metal_render_readback_ns",
    "metal_gpu_command_ns": "metal_gpu_command_ns",
}


def expected_stdout(inputs):
    # Literal fixture contract from fixtures/pe/authored-session/session.c
    # and crates/cli/tests/pe_session.rs. Hash our expected RGBA bytes.
    lines = ["ready"]
    red = bytes((255, 0, 0, 255))
    for sequence, value in enumerate(inputs, 1):
        clear = bytes((value, sequence, 0x3c, 255))
        row = clear * 3 + red if value % 2 else red + clear * 3
        rgba = row * 3
        lines.append(
            f"frame {sequence} width=4 height=3 sha256={sha256(rgba).hexdigest()} "
            f"rgba={rgba.hex()}"
        )
    lines.append(f"done frames={len(inputs)}")
    return "\n".join(lines) + "\n"


def query(*args):
    try:
        completed = subprocess.run(
            args, capture_output=True, check=True, text=True, timeout=5
        )
    except (OSError, subprocess.SubprocessError):
        return None
    return completed.stdout.strip()


def file_digest(path):
    digest = sha256()
    with path.open("rb") as stream:
        for chunk in iter(lambda: stream.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def native_executable(path):
    description = query("/usr/bin/file", "-b", path)
    slices = query("/usr/bin/lipo", "-archs", path)
    dependencies = query("/usr/bin/otool", "-arch", "arm64", "-L", path)
    if (
        not description or "Mach-O" not in description or "executable" not in description
        or not slices or "arm64" not in slices.split() or not dependencies
    ):
        raise ValueError(f"{path.name} requires a verifiable arm64 Mach-O executable")
    return {
        "file_type": description,
        "architectures": slices.split(),
        # otool's first line contains the user-provided executable path.
        "linked_dependencies": [line.strip() for line in dependencies.splitlines()[1:]],
        "sha256": file_digest(path),
    }


def power_state():
    battery = query("/usr/bin/pmset", "-g", "batt")
    return {
        "power_source": battery.splitlines()[0] if battery else None,
        "thermal_status": query("/usr/bin/pmset", "-g", "therm"),
        "system_swap": query("/usr/sbin/sysctl", "-n", "vm.swapusage"),
        "load_average": os.getloadavg(),
    }


def run_session(command, env, requests, expected, output, label, timeout):
    transcript = output / f"{label}.stdout"
    diagnostics = output / f"{label}.stderr"
    started = time.monotonic_ns()
    with transcript.open("wb") as stdout, diagnostics.open("wb") as stderr:
        with subprocess.Popen(
            command, env=env, stdin=subprocess.PIPE, stdout=stdout, stderr=stderr,
            start_new_session=True,
        ) as process:
            try:
                process.communicate(requests, timeout=timeout)
            except (subprocess.TimeoutExpired, KeyboardInterrupt):
                # Stop the supervisor and its worker together.
                try:
                    os.killpg(process.pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
                process.wait()
                raise
            if process.returncode:
                raise ValueError(f"{label} exited with status {process.returncode}")
    elapsed_ns = time.monotonic_ns() - started
    if transcript.read_bytes() != expected.encode("ascii"):
        raise ValueError(f"{label} did not match the exact expected frames and completion")
    return diagnostics.read_text(encoding="utf-8"), elapsed_ns


def fields(text, marker):
    records = []
    for line in text.splitlines():
        if line.startswith(marker + " "):
            record = {}
            for field in line.split()[1:]:
                name, value = field.split("=", 1)
                if name in record or (value != "none" and not value.isdecimal()):
                    raise ValueError(f"invalid {marker} field {name}")
                record[name] = None if value == "none" else int(value)
            records.append(record)
    return records


def timings(diagnostics, frame_count):
    frames = fields(diagnostics, "frame-profile")
    sessions = fields(diagnostics, "session-profile")
    if len(frames) != frame_count or len(sessions) != 1:
        raise ValueError("unexpected frame or session profile count")
    for sequence, frame in enumerate(frames, 1):
        input_ns, interval_ns, readback_ns, gpu_ns = (
            frame[field] for field in PHASES.values()
        )
        if (
            frame["sequence"] != sequence or frame["metal_draws"] != 1
            or input_ns is None or input_ns <= 0 or readback_ns is None or readback_ns <= 0
            or (sequence == 1 and interval_ns is not None)
            or (sequence > 1 and (interval_ns is None or interval_ns <= 0))
            or frame["metal_gpu_timed_draws"] != int(gpu_ns is not None)
        ):
            raise ValueError(f"incomplete native Metal timing for frame {sequence}")
    for field in ("elapsed_ns", "entry_guest_steps", "dbt_instructions"):
        if not sessions[0][field]:
            raise ValueError(f"missing session profile activity for {field}")
    return frames, sessions[0]


def summarize(values):
    samples = sorted(value for value in values if value is not None)
    if not samples:
        return {"samples": 0, "p50": None, "p95": None, "p99": None}
    return {
        "samples": len(samples),
        "p50": statistics.median(samples),
        "p95": samples[math.ceil(0.95 * len(samples)) - 1],
        "p99": samples[math.ceil(0.99 * len(samples)) - 1],
    }


def write_json(path, data):
    path.write_text(json.dumps(data, indent=2, allow_nan=False) + "\n", encoding="utf-8")


def bounded_int(low, high):
    def parse(value):
        try:
            number = int(value)
        except ValueError:
            raise argparse.ArgumentTypeError("expected an integer") from None
        if not low <= number <= high:
            raise argparse.ArgumentTypeError(f"expected a value from {low} through {high}")
        return number
    return parse


def benchmark(options):
    if sys.platform != "darwin" or platform.machine() != "arm64":
        raise ValueError("run this benchmark from native arm64 macOS")
    fixture = options.fixture.resolve(strict=True)
    session = options.session.resolve(strict=True)
    if fixture.name != "authored-session.exe":
        raise ValueError("use authored-session.exe built by the repository fixture script")
    pe_digest = file_digest(fixture)
    host_binary = native_executable(session)
    checkout_status = query("git", "status", "--porcelain")
    output = options.output
    output.mkdir(parents=True, exist_ok=False)

    inputs = INPUTS * options.repeats
    requests = "".join(f"{value}\n" for value in inputs).encode("ascii")
    expected = expected_stdout(inputs)
    (output / "requests.txt").write_bytes(requests)
    (output / "expected.stdout").write_text(expected, encoding="ascii")
    env = {
        key: value for key, value in os.environ.items()
        if not key.startswith(("XENORA_", "MTL_", "METAL_"))
    }
    env["XENORA_MEMORY_PROFILE"] = options.memory_profile
    if options.jit_cache_mib is not None:
        env["XENORA_JIT_CACHE_MIB"] = str(options.jit_cache_mib)
    env["MTL_DEBUG_LAYER"] = "0"
    env["MTL_SHADER_VALIDATION"] = "0"
    phase_timeout = min(15, options.timeout)
    command = [
        "/usr/bin/arch", "-arm64", session, "--pe", fixture, "--sha256", pe_digest,
        "--experimental", "--graphics-backend", "metal", "--pixels",
        "--phase-seconds", str(phase_timeout),
    ]
    metadata = {
        "format_version": 1,
        "fixture": fixture.name,
        "fixture_sha256": pe_digest,
        "resolution": [FRAME_WIDTH, FRAME_HEIGHT],
        "graphics_backend": "metal",
        "memory_profile_policy_requested": options.memory_profile,
        "jit_cache_mib_requested": options.jit_cache_mib,
        "inputs": inputs,
        "input_protocol": "Scripted requests prequeued on stdin with no user think time.",
        "timed_runs": options.runs,
        "phase_timeout_s": phase_timeout,
        "per_process_timeout_s": options.timeout,
        "declared_build": options.build_label,
        "host": {
            "machine": platform.machine(),
            "macos_version": query("/usr/bin/sw_vers", "-productVersion"),
            "chip": query("/usr/sbin/sysctl", "-n", "machdep.cpu.brand_string"),
            "physical_memory_bytes": query("/usr/sbin/sysctl", "-n", "hw.memsize"),
            "active_sdk_version": query("/usr/bin/xcrun", "--sdk", "macosx", "--show-sdk-version"),
        },
        "invocation_checkout": {
            "revision": query("git", "rev-parse", "HEAD"),
            "dirty": bool(checkout_status) if checkout_status is not None else None,
        },
        "session_binary": host_binary,
        "cache_protocol": "Fresh supervisor and worker per run. First frame and later frames are summarized separately. OS and driver caches persist across runs.",
        "latency_scope": "Frame timing starts at worker input receipt and stops at the guest frame callback, before the worker writes pixels to the pipe. It includes Metal render and readback. There is no display scanout.",
        "percentiles": "p50 is the median. p95 and p99 use nearest rank. Missing GPU timestamps are excluded.",
        "validation_protocol": "One separate process with Metal API and shader validation enabled, then timed processes with both disabled. Every process checks exact pixel output.",
    }
    write_json(output / "manifest.json", metadata)

    # Verify an ordinary run before gathering timings. Each timed run repeats
    # the exact output check before contributing any timing samples.
    validation_env = dict(env, MTL_DEBUG_LAYER="1", MTL_SHADER_VALIDATION="1", XENORA_JIT_TRACE="1")
    if options.memory_ledger:
        validation_env["XENORA_MEMORY_LEDGER"] = "1"
    diagnostics, _ = run_session(
        command, validation_env, requests, expected, output, "validation", options.timeout
    )
    jit_startup = next(
        (line for line in diagnostics.splitlines() if line.startswith("[jit-cache] capacity_bytes=")),
        None,
    )
    if options.memory_profile != "auto" and (
        not jit_startup or f"memory_profile={PROFILE_NAMES[options.memory_profile]} " not in jit_startup
    ):
        raise ValueError("hosted runtime did not report the requested JIT profile")
    if options.jit_cache_mib is not None:
        if jit_startup is None:
            raise ValueError("hosted runtime did not report a JIT cache capacity")
        capacity = int(jit_startup.split("capacity_bytes=", 1)[1].split()[0])
        requested = options.jit_cache_mib * 1024 * 1024
        if capacity <= 0 or capacity > requested or (options.memory_profile == "auto" and capacity != requested):
            raise ValueError("hosted runtime did not apply the requested JIT cache ceiling")
    metadata["observed_jit_startup"] = jit_startup
    if options.memory_ledger:
        ledgers = [
            json.loads(line.removeprefix("memory-ledger "))
            for line in diagnostics.splitlines()
            if line.startswith("memory-ledger ")
        ]
        if (
            len(ledgers) != 1 or ledgers[0]["schema_version"] != 1
            or ledgers[0]["scope"] != "hosted_pe_worker"
            or not ledgers[0]["guest_sample_boundaries"] or ledgers[0]["metal_device"] is None
        ):
            raise ValueError("native validation worker did not report guest and Metal memory")
        readings = ledgers[0]["readings"]
        for key in (
            "process_resident_bytes", "process_physical_footprint_bytes",
            "guest_occupied_virtual_union_bytes", "jit_mapping_capacity_bytes",
            "metal_device_allocated_bytes",
        ):
            if not readings.get(key, {}).get("available_samples"):
                raise ValueError(f"native validation worker did not observe {key}")
        policy = ledgers[0]["jit_policy"]
        mapping = readings["jit_mapping_capacity_bytes"]["first"]
        if (
            policy is None or policy["requested_profile"] != options.memory_profile
            or policy["hard_mapping_capacity_bytes"] != mapping
            or policy["normalized_override_mib"] != options.jit_cache_mib
        ):
            raise ValueError("worker did not observe the expected hosted JIT policy")
        if options.jit_cache_mib is None:
            override_status = "unset"
        elif mapping < options.jit_cache_mib * 1024 * 1024:
            override_status = "clamped"
        else:
            override_status = "applied"
        if policy["override_status"] != override_status:
            raise ValueError("worker did not observe the expected JIT override decision")
        # Authored session holds two 3x4 f32 vertex sets and one RGBA target.
        expected_graphics_bytes = 2 * 3 * 4 * 4 + FRAME_RGBA_BYTES
        graphics = readings.get("graphics_live_resource_vec_payload_bytes", {})
        if (
            not graphics.get("available_samples")
            or graphics["sampled_peak"] != expected_graphics_bytes
            or graphics["latest_observation"] != 0
        ):
            raise ValueError("worker did not observe the expected graphics payload and release")
        write_json(output / "memory-ledger.json", ledgers[0])
    metadata["memory_ledger_in_validation_only"] = options.memory_ledger
    write_json(output / "manifest.json", metadata)
    runs = []
    before = power_state()
    for number in range(1, options.runs + 1):
        label = f"run-{number:02d}"
        diagnostics, elapsed = run_session(
            [*command, "--frame-profile"], env, requests, expected, output, label, options.timeout
        )
        if any(line.startswith("memory-ledger ") for line in diagnostics.splitlines()):
            raise ValueError("a timed worker unexpectedly enabled the memory sampler")
        frames, worker = timings(diagnostics, len(inputs))
        record = {"process_wall_ns": elapsed, "frames": frames, "worker": worker}
        write_json(output / f"{label}.json", record)
        runs.append(record)

    groups = {
        "all": [frame for run in runs for frame in run["frames"]],
        "first_frame": [run["frames"][0] for run in runs],
        "later_frames": [frame for run in runs for frame in run["frames"][1:]],
    }
    report = {
        "verified_processes": len(runs) + 1,
        "verified_frames": (len(runs) + 1) * len(inputs),
        "timed_frames": len(groups["all"]),
        "frame_payload_accounting": {
            "scope": "Logical bytes derived from verified dimensions and one offscreen Metal draw per timed frame. The counts exclude physical traffic and non-frame pipe messages.",
            "native_texture_readback_bytes": len(groups["all"]) * FRAME_RGBA_BYTES,
            "worker_pipe_rgba_bytes": len(groups["all"]) * FRAME_RGBA_BYTES,
            "worker_pipe_frame_header_bytes": len(groups["all"]) * FRAME_WIRE_HEADER_BYTES,
        },
        "process_wall_ns": summarize(run["process_wall_ns"] for run in runs),
        "frame_timings": {
            group: {
                phase: summarize(frame[reported] for frame in frames)
                for phase, reported in PHASES.items()
            }
            for group, frames in groups.items()
        },
        "power_and_thermal_before_runs": before,
        "power_and_thermal_after_runs": power_state(),
    }
    write_json(output / "summary.json", report)
    print(
        f"Verified {report['verified_frames']} authored frames, "
        f"including {report['timed_frames']} timed frames."
    )
    print(output / "summary.json")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--session", required=True, type=Path, help="native release xenora-pe-session")
    parser.add_argument("--fixture", required=True, type=Path, help="built authored-session.exe")
    parser.add_argument("--output", required=True, type=Path, help="new directory under local artifacts")
    parser.add_argument("--runs", default=5, type=bounded_int(1, 15))
    parser.add_argument("--repeats", default=1, type=bounded_int(1, 21), help="input triplets per process")
    parser.add_argument("--timeout", default=45, type=bounded_int(1, 120), help="seconds per process")
    parser.add_argument("--build-label", default="unknown", help="build configuration of the supplied binary")
    parser.add_argument("--memory-profile", default="auto", choices=PROFILE_NAMES)
    parser.add_argument("--jit-cache-mib", type=bounded_int(1, 256), help="override the hosted JIT ceiling")
    parser.add_argument("--memory-ledger", action="store_true", help="sample memory in the untimed validation worker")
    options = parser.parse_args()
    try:
        benchmark(options)
    except (KeyError, OSError, ValueError, subprocess.SubprocessError) as error:
        parser.exit(1, f"{error}. Check raw logs if present in {options.output}.\n")


if __name__ == "__main__":
    main()
