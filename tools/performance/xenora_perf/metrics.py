# SPDX-License-Identifier: GPL-3.0-or-later
"""Process measurement, Apple Silicon telemetry, and benchmark collectors."""

from __future__ import annotations

from dataclasses import asdict, dataclass, field
import json
import math
import os
from pathlib import Path
import platform
import re
import statistics
import struct
import subprocess
import sys
import tempfile
import threading
import time
from typing import Any, Callable, Sequence


SCHEMA_VERSION = 1

_UNITS_HIGHER_IS_BETTER = frozenset({"ips", "mips", "ops/s", "bytes/s", "mib/s", "pct"})
_UNITS_LOWER_IS_BETTER = frozenset({"ns", "us", "ms", "s", "bytes", "kib", "mib"})


def _percentile(sorted_values: Sequence[float], fraction: float) -> float:
    """Compute linear-interpolated percentile over a non-empty sorted sequence."""
    if not sorted_values:
        raise ValueError("cannot compute percentile of empty sequence")
    if fraction <= 0.0:
        return float(sorted_values[0])
    if fraction >= 1.0:
        return float(sorted_values[-1])
    position = fraction * (len(sorted_values) - 1)
    lower = math.floor(position)
    upper = math.ceil(position)
    if lower == upper:
        return float(sorted_values[lower])
    weight = position - lower
    return float(sorted_values[lower] * (1.0 - weight) + sorted_values[upper] * weight)


@dataclass(frozen=True)
class SampleStats:
    """Distribution summary over finite numeric samples."""

    count: int
    median: float
    mean: float
    stdev: float
    min: float
    q1: float
    q3: float
    iqr: float
    mad: float
    p90: float
    p95: float
    p99: float
    max: float


def summarize_samples(samples: Sequence[float]) -> SampleStats:
    """Summarize samples; rejects empty or non-finite inputs."""
    if not samples:
        raise ValueError("summarize_samples requires at least one sample")
    values = [float(v) for v in samples]
    if any(not math.isfinite(v) for v in values):
        raise ValueError("benchmark samples must all be finite")
    ordered = sorted(values)
    med = _percentile(ordered, 0.5)
    q1 = _percentile(ordered, 0.25)
    q3 = _percentile(ordered, 0.75)
    deviations = sorted(abs(v - med) for v in ordered)
    return SampleStats(
        count=len(ordered),
        median=med,
        mean=statistics.fmean(ordered),
        stdev=statistics.pstdev(ordered) if len(ordered) > 1 else 0.0,
        min=ordered[0],
        q1=q1,
        q3=q3,
        iqr=q3 - q1,
        mad=_percentile(deviations, 0.5),
        p90=_percentile(ordered, 0.90),
        p95=_percentile(ordered, 0.95),
        p99=_percentile(ordered, 0.99),
        max=ordered[-1],
    )


def default_direction(unit: str) -> str:
    """Infer optimization direction ('higher' or 'lower') from unit."""
    norm = unit.strip().lower()
    if norm in _UNITS_HIGHER_IS_BETTER:
        return "higher"
    if norm in _UNITS_LOWER_IS_BETTER:
        return "lower"
    return "lower"


@dataclass(frozen=True)
class MetricRecord:
    """Normalized performance metric with environment identity and samples."""

    name: str
    unit: str
    workload: str
    direction: str
    warmup: int
    samples: tuple[float, ...]
    stats: SampleStats
    extra: dict[str, Any] = field(default_factory=dict)

    @classmethod
    def from_samples(
        cls,
        *,
        name: str,
        unit: str,
        workload: str,
        samples: Sequence[float],
        warmup: int = 0,
        direction: str | None = None,
        extra: dict[str, Any] | None = None,
    ) -> MetricRecord:
        stats = summarize_samples(samples)
        return cls(
            name=name,
            unit=unit,
            workload=workload,
            direction=direction or default_direction(unit),
            warmup=warmup,
            samples=tuple(float(v) for v in samples),
            stats=stats,
            extra=dict(extra or {}),
        )

    def to_dict(self) -> dict[str, Any]:
        return {
            "name": self.name,
            "unit": self.unit,
            "workload": self.workload,
            "direction": self.direction,
            "warmup": self.warmup,
            "samples": list(self.samples),
            "stats": asdict(self.stats),
            "extra": self.extra,
        }


@dataclass(frozen=True)
class ProcessSample:
    """Single child-process execution profile collected via os.wait4."""

    wall_seconds: float
    user_seconds: float
    sys_seconds: float
    cpu_utilization_pct: float
    peak_rss_bytes: int
    minor_faults: int
    major_faults: int
    voluntary_ctx_switches: int
    involuntary_ctx_switches: int
    returncode: int
    stdout: str = ""
    stderr: str = ""


def _decode_wait_status(status: int) -> int:
    if hasattr(os, "waitstatus_to_exitcode"):
        return os.waitstatus_to_exitcode(status)
    if os.WIFEXITED(status):
        return os.WEXITSTATUS(status)
    if os.WIFSIGNALED(status):
        return -os.WTERMSIG(status)
    return 1


def run_measured(
    argv: Sequence[str],
    *,
    cwd: Path | None = None,
    env: dict[str, str] | None = None,
    timeout: float = 60.0,
    capture_output: bool = True,
    max_capture_bytes: int = 1024 * 1024,
) -> ProcessSample:
    """Execute a command and measure wall latency, peak RSS, and CPU utilization via os.wait4."""
    stdout_f = tempfile.TemporaryFile() if capture_output else None
    stderr_f = tempfile.TemporaryFile() if capture_output else None
    proc: subprocess.Popen[bytes] | None = None
    timer: threading.Timer | None = None
    timed_out = threading.Event()
    try:
        t0 = time.perf_counter_ns()
        proc = subprocess.Popen(
            list(argv),
            cwd=str(cwd) if cwd else None,
            env=env,
            stdin=subprocess.DEVNULL,
            stdout=stdout_f if stdout_f is not None else subprocess.DEVNULL,
            stderr=stderr_f if stderr_f is not None else subprocess.DEVNULL,
        )
        if timeout > 0:
            def _kill() -> None:
                timed_out.set()
                try:
                    proc.kill()
                except OSError:
                    pass

            timer = threading.Timer(timeout, _kill)
            timer.daemon = True
            timer.start()

        _, status, rusage = os.wait4(proc.pid, 0)
        t1 = time.perf_counter_ns()
        if timer is not None:
            timer.cancel()
        # Synchronize Popen internal state so __del__ does not warn or re-wait.
        rc = _decode_wait_status(status)
        proc.returncode = rc
        if timed_out.is_set():
            raise TimeoutError(f"command timed out after {timeout:.2f}s: {' '.join(argv)}")

        wall_s = max((t1 - t0) / 1e9, 1e-9)
        user_s = float(rusage.ru_utime)
        sys_s = float(rusage.ru_stime)
        cpu_util = ((user_s + sys_s) / wall_s) * 100.0
        rss_bytes = int(rusage.ru_maxrss) if sys.platform == "darwin" else int(rusage.ru_maxrss) * 1024

        out_text = ""
        err_text = ""
        if stdout_f is not None:
            stdout_f.seek(0)
            out_text = stdout_f.read(max_capture_bytes).decode("utf-8", errors="replace")
        if stderr_f is not None:
            stderr_f.seek(0)
            err_text = stderr_f.read(max_capture_bytes).decode("utf-8", errors="replace")

        return ProcessSample(
            wall_seconds=wall_s,
            user_seconds=user_s,
            sys_seconds=sys_s,
            cpu_utilization_pct=cpu_util,
            peak_rss_bytes=rss_bytes,
            minor_faults=int(rusage.ru_minflt),
            major_faults=int(rusage.ru_majflt),
            voluntary_ctx_switches=int(rusage.ru_nvcsw),
            involuntary_ctx_switches=int(rusage.ru_nivcsw),
            returncode=rc,
            stdout=out_text,
            stderr=err_text,
        )
    finally:
        if timer is not None:
            timer.cancel()
        if stdout_f is not None:
            stdout_f.close()
        if stderr_f is not None:
            stderr_f.close()


def _cmd_text(argv: Sequence[str], cwd: Path | None = None) -> str:
    try:
        res = subprocess.run(
            list(argv),
            cwd=str(cwd) if cwd else None,
            capture_output=True,
            text=True,
            timeout=10,
            check=False,
        )
        return res.stdout.strip() if res.returncode == 0 and res.stdout.strip() else "unknown"
    except (OSError, subprocess.SubprocessError):
        return "unknown"


@dataclass(frozen=True)
class HostEnvironment:
    """Host hardware, OS, toolchain, revision, power, and thermal metadata."""

    hardware: str
    arch: str
    os_version: str
    os_build: str
    logical_cpus: str
    perf_cores: str
    eff_cores: str
    memory_gib: float | None
    rustc: str
    python: str
    commit: str
    dirty: bool
    power_source: str
    thermal: str
    load_average: str

    @classmethod
    def detect(cls, repo_root: Path) -> HostEnvironment:
        power_raw = _cmd_text(["pmset", "-g", "batt"])
        power_line = next(
            (line.strip() for line in power_raw.splitlines() if "drawing from" in line),
            "unknown",
        )
        therm_raw = _cmd_text(["pmset", "-g", "therm"])
        therm_lines = "; ".join(line.strip() for line in therm_raw.splitlines() if line.strip()) or "unknown"
        mem_raw = _cmd_text(["sysctl", "-n", "hw.memsize"])
        mem_gib = round(int(mem_raw) / (1024 ** 3), 2) if mem_raw.isdigit() else None
        status_out = _cmd_text(["git", "status", "--porcelain"], cwd=repo_root)
        return cls(
            hardware=_cmd_text(["sysctl", "-n", "machdep.cpu.brand_string"]),
            arch=platform.machine(),
            os_version=_cmd_text(["sw_vers", "-productVersion"]),
            os_build=_cmd_text(["sw_vers", "-buildVersion"]),
            logical_cpus=_cmd_text(["sysctl", "-n", "hw.ncpu"]),
            perf_cores=_cmd_text(["sysctl", "-n", "hw.perflevel0.physicalcpu"]),
            eff_cores=_cmd_text(["sysctl", "-n", "hw.perflevel1.physicalcpu"]),
            memory_gib=mem_gib,
            rustc=_cmd_text(["rustc", "--version"]),
            python=platform.python_version(),
            commit=_cmd_text(["git", "rev-parse", "HEAD"], cwd=repo_root),
            dirty=(status_out == "unknown" or bool(status_out)),
            power_source=power_line,
            thermal=therm_lines,
            load_average=_cmd_text(["sysctl", "-n", "vm.loadavg"]),
        )

    def to_dict(self) -> dict[str, Any]:
        return asdict(self)


def _measure_command_samples(
    name: str,
    workload: str,
    argv: Sequence[str],
    *,
    cwd: Path,
    warmup: int,
    reps: int,
    allowed_rcs: tuple[int, ...] = (0,),
    env: dict[str, str] | None = None,
) -> list[MetricRecord]:
    """Run a command warmup+reps times and emit latency, peak RSS, and CPU utilization."""
    wall_ms: list[float] = []
    rss_kib: list[float] = []
    cpu_pct: list[float] = []
    for idx in range(warmup + reps):
        sample = run_measured(argv, cwd=cwd, env=env)
        if sample.returncode not in allowed_rcs:
            raise RuntimeError(
                f"{name} failed (rc={sample.returncode}): {sample.stderr.strip()[:240]}"
            )
        if idx >= warmup:
            wall_ms.append(sample.wall_seconds * 1e3)
            rss_kib.append(sample.peak_rss_bytes / 1024.0)
            cpu_pct.append(sample.cpu_utilization_pct)
    return [
        MetricRecord.from_samples(
            name=f"{name}/latency",
            unit="ms",
            workload=workload,
            warmup=warmup,
            samples=wall_ms,
        ),
        MetricRecord.from_samples(
            name=f"{name}/peak_rss",
            unit="kib",
            workload=workload,
            warmup=warmup,
            samples=rss_kib,
        ),
        MetricRecord.from_samples(
            name=f"{name}/cpu_utilization",
            unit="pct",
            workload=workload,
            direction="higher",
            warmup=warmup,
            samples=cpu_pct,
        ),
    ]


def _build_minimal_loop_pe(iterations: int) -> tuple[bytes, int]:
    """Generate a tiny self-contained x86-64 PE32+ binary running `iterations * 4 + 4` instructions."""
    code = bytearray()
    code += b"\x48\xb9" + struct.pack("<Q", iterations)
    code += b"\x48\x83\xec\x10"
    loop_start = len(code)
    code += b"\x48\x01\xc8"        # add rax, rcx
    code += b"\x48\x89\x04\x24"    # mov [rsp], rax
    code += b"\x48\xff\xc9"        # dec rcx
    rel = loop_start - (len(code) + 2)
    code += b"\x75" + struct.pack("<b", rel)
    code += b"\x48\x83\xc4\x10"    # add rsp, 16
    code += b"\xf4"                # hlt
    total_instructions = iterations * 4 + 4

    raw_size = (len(code) + 511) & ~511
    virt_size = len(code)
    size_of_image = 0x1000 + ((virt_size + 0xFFF) & ~0xFFF)
    headers_size = 0x200
    pe = bytearray(headers_size)
    pe[0:2] = b"MZ"
    struct.pack_into("<I", pe, 0x3C, 0x80)
    pe[0x80:0x84] = b"PE\0\0"
    struct.pack_into("<HHIIIHH", pe, 0x84, 0x8664, 1, 0, 0, 0, 240, 0x0022)
    opt = 0x98
    struct.pack_into("<HBBIIIII", pe, opt, 0x020B, 14, 0, raw_size, 0, 0, 0x1000, 0x1000)
    struct.pack_into(
        "<QIIHHHHHHIIIIHHQQQQII",
        pe,
        opt + 24,
        0x140000000,
        0x1000,
        0x200,
        6,
        0,
        0,
        0,
        6,
        0,
        0,
        size_of_image,
        headers_size,
        0,
        3,
        0x8160,
        0x100000,
        0x1000,
        0x100000,
        0x1000,
        0,
        16,
    )
    sec = opt + 240
    pe[sec : sec + 8] = b".text\x00\x00\x00"
    struct.pack_into(
        "<IIIIIIHHI", pe, sec + 8, virt_size, 0x1000, raw_size, headers_size, 0, 0, 0, 0, 0x60000020
    )
    pe.extend(code)
    pe.extend(b"\x00" * (raw_size - len(code)))
    return bytes(pe), total_instructions


def collect_cli_suite(
    repo_root: Path,
    cli_bin: Path,
    scratch_dir: Path,
    *,
    warmup: int = 2,
    reps: int = 9,
) -> list[MetricRecord]:
    """Measure cold/warm CLI startup, PE inspection/probing, and trace overhead."""
    scratch_dir.mkdir(parents=True, exist_ok=True)
    probe_out = scratch_dir / "probe_report"
    fixture_startup = repo_root / "fixtures/pe/xtre-startup.exe"
    fixture_local_mem = repo_root / "fixtures/pe/local-memory/local-memory.exe"
    fixture_trusted = repo_root / "fixtures/pe/trusted-runner.exe"

    records: list[MetricRecord] = []
    # Cold single-shot measurement before warmup
    cold_info = run_measured([str(cli_bin), "info"], cwd=repo_root)
    if cold_info.returncode == 0:
        records.append(
            MetricRecord.from_samples(
                name="cli/info/cold_latency",
                unit="ms",
                workload="xenora info first-process invocation",
                warmup=0,
                samples=[cold_info.wall_seconds * 1e3],
            )
        )
    records.extend(
        _measure_command_samples(
            "cli/info/warm",
            "xenora info repeated invocations",
            [str(cli_bin), "info"],
            cwd=repo_root,
            warmup=warmup,
            reps=reps,
        )
    )
    records.extend(
        _measure_command_samples(
            "cli/inspect_text",
            f"xenora inspect {fixture_startup.name}",
            [str(cli_bin), "inspect", str(fixture_startup)],
            cwd=repo_root,
            warmup=warmup,
            reps=reps,
        )
    )
    records.extend(
        _measure_command_samples(
            "cli/inspect_compat_json",
            f"xenora inspect --format compat-json {fixture_startup.name}",
            [str(cli_bin), "inspect", str(fixture_startup), "--format", "compat-json"],
            cwd=repo_root,
            warmup=warmup,
            reps=reps,
        )
    )
    records.extend(
        _measure_command_samples(
            "cli/probe",
            f"xenora probe --pe {fixture_startup.name}",
            [str(cli_bin), "probe", "--pe", str(fixture_startup), "--report", str(probe_out)],
            cwd=repo_root,
            warmup=warmup,
            reps=reps,
        )
    )
    if fixture_local_mem.is_file():
        records.extend(
            _measure_command_samples(
                "cli/run_local_memory/plain",
                "xenora run local-memory.exe (plain)",
                [str(cli_bin), "run", "--pe", str(fixture_local_mem), "--experimental"],
                cwd=repo_root,
                warmup=warmup,
                reps=reps,
            )
        )
        records.extend(
            _measure_command_samples(
                "cli/run_local_memory/trace",
                "xenora run local-memory.exe (--trace)",
                [str(cli_bin), "run", "--pe", str(fixture_local_mem), "--experimental", "--trace"],
                cwd=repo_root,
                warmup=warmup,
                reps=reps,
            )
        )
    if fixture_trusted.is_file():
        records.extend(
            _measure_command_samples(
                "cli/run_trusted_runner",
                "xenora run trusted-runner.exe",
                [str(cli_bin), "run", "--pe", str(fixture_trusted), "--experimental"],
                cwd=repo_root,
                warmup=warmup,
                reps=reps,
            )
        )
    return records


def collect_guest_ips(
    repo_root: Path,
    cli_bin: Path,
    scratch_dir: Path,
    *,
    iterations: int = 25_000_000,
    warmup: int = 1,
    reps: int = 5,
) -> list[MetricRecord]:
    """Measure end-to-end guest instructions per second (MIPS), peak RSS, and CPU utilization."""
    scratch_dir.mkdir(parents=True, exist_ok=True)
    pe_bytes, expected_insns = _build_minimal_loop_pe(iterations)
    pe_path = scratch_dir / f"ips_loop_{iterations}.exe"
    pe_path.write_bytes(pe_bytes)
    budget = expected_insns + 10_000
    argv = [
        str(cli_bin),
        "run",
        "--pe",
        str(pe_path),
        "--experimental",
        "--max-steps",
        str(budget),
        "--wall-seconds",
        "60",
    ]
    step_re = re.compile(r"after (\d+) entry steps: Halt")
    mips_wall: list[float] = []
    mips_cpu: list[float] = []
    rss_kib: list[float] = []
    cpu_pct: list[float] = []
    wall_ms: list[float] = []

    for idx in range(warmup + reps):
        sample = run_measured(argv, cwd=repo_root)
        match = step_re.search(sample.stderr)
        if not match:
            raise RuntimeError(f"guest IPS run did not reach Halt: {sample.stderr.strip()[:240]}")
        executed = int(match.group(1))
        if executed != expected_insns:
            raise RuntimeError(f"expected {expected_insns} guest instructions, got {executed}")
        if idx >= warmup:
            cpu_s = max(sample.user_seconds + sample.sys_seconds, 1e-9)
            mips_wall.append((executed / sample.wall_seconds) / 1e6)
            mips_cpu.append((executed / cpu_s) / 1e6)
            rss_kib.append(sample.peak_rss_bytes / 1024.0)
            cpu_pct.append(sample.cpu_utilization_pct)
            wall_ms.append(sample.wall_seconds * 1e3)

    workload_desc = f"synthetic x86-64 ALU+stack loop ({expected_insns:,} guest instructions)"
    return [
        MetricRecord.from_samples(
            name="guest/loop/wall_mips",
            unit="mips",
            workload=workload_desc,
            direction="higher",
            warmup=warmup,
            samples=mips_wall,
        ),
        MetricRecord.from_samples(
            name="guest/loop/cpu_mips",
            unit="mips",
            workload=workload_desc,
            direction="higher",
            warmup=warmup,
            samples=mips_cpu,
        ),
        MetricRecord.from_samples(
            name="guest/loop/latency",
            unit="ms",
            workload=workload_desc,
            warmup=warmup,
            samples=wall_ms,
        ),
        MetricRecord.from_samples(
            name="guest/loop/peak_rss",
            unit="kib",
            workload=workload_desc,
            warmup=warmup,
            samples=rss_kib,
        ),
        MetricRecord.from_samples(
            name="guest/loop/cpu_utilization",
            unit="pct",
            workload=workload_desc,
            direction="higher",
            warmup=warmup,
            samples=cpu_pct,
        ),
    ]


def parse_dbt_bench_json(workload: str, mode: str, doc: dict[str, Any]) -> list[MetricRecord]:
    """Convert one `dbt_bench` JSON document into normalized MetricRecords."""
    records: list[MetricRecord] = []
    workload_info = doc["workload"]
    insns = int(workload_info["guest_instructions"])
    warmup_rounds = int(workload_info.get("warmup_rounds", 10))
    timings = doc["timings"]
    for engine_key, engine_label in (
        ("interpreter", "interpreter"),
        ("cold_dbt", "dbt_cold"),
        ("warm_dbt", "dbt_warm"),
    ):
        t = timings[engine_key]
        median_us = float(t["median_ns"]) / 1e3
        median_mips = float(t["median_mips"])
        extra = {
            "samples": t.get("samples"),
            "min_us": float(t["min_ns"]) / 1e3,
            "max_us": float(t["max_ns"]) / 1e3,
            "p95_us": float(t["p95_ns"]) / 1e3,
            "p99_us": float(t["p99_ns"]) / 1e3,
            "iqr_us": float(t["iqr_ns"]) / 1e3,
        }
        records.append(
            MetricRecord.from_samples(
                name=f"dbt/{workload}/{mode}/{engine_label}/latency",
                unit="us",
                workload=f"{workload} ({insns} insns, linking={mode})",
                warmup=warmup_rounds,
                samples=[median_us],
                extra=extra,
            )
        )
        records.append(
            MetricRecord.from_samples(
                name=f"dbt/{workload}/{mode}/{engine_label}/mips",
                unit="mips",
                workload=f"{workload} ({insns} insns, linking={mode})",
                direction="higher",
                warmup=warmup_rounds,
                samples=[median_mips],
                extra=extra,
            )
        )
    cold_prof = doc.get("dispatch_details", {}).get("profile", {}).get("cold")
    if isinstance(cold_prof, dict):
        for phase_key in (
            "translation_ns",
            "decode_ns",
            "codegen_ns",
            "jit_publish_ns",
            "native_dispatch_ns",
        ):
            if phase_key in cold_prof:
                records.append(
                    MetricRecord.from_samples(
                        name=f"dbt/{workload}/{mode}/profile_cold/{phase_key[:-3]}",
                        unit="us",
                        workload=f"{workload} instrumented cold profile (linking={mode})",
                        samples=[float(cold_prof[phase_key]) / 1e3],
                    )
                )
    return records


def collect_dbt_bench(
    repo_root: Path,
    scratch_dir: Path,
    *,
    workloads: Sequence[str] = ("add-chain", "branch-loop", "call-return-loop", "checked-memory"),
) -> list[MetricRecord]:
    """Run xenora-loader's dbt_bench across workloads and parse its JSON exports."""
    scratch_dir.mkdir(parents=True, exist_ok=True)
    records: list[MetricRecord] = []
    for workload in workloads:
        json_base = scratch_dir / f"dbt_{workload}.json"
        env = dict(os.environ)
        env.update(
            {
                "XENORA_DBT_BENCH_WORKLOAD": workload,
                "XENORA_DBT_BENCH_LINKING": "paired",
                "XENORA_DBT_BENCH_PROFILE": "1",
                "XENORA_DBT_BENCH_JSON": str(json_base),
            }
        )
        res = run_measured(
            [
                "cargo",
                "bench",
                "--locked",
                "--target",
                "aarch64-apple-darwin",
                "-p",
                "xenora-loader",
                "--bench",
                "dbt_bench",
            ],
            cwd=repo_root,
            env=env,
            timeout=180.0,
        )
        if res.returncode != 0:
            raise RuntimeError(f"dbt_bench ({workload}) failed: {res.stderr.strip()[:300]}")

        for suffix, mode in ((".off.json", "unlinked"), (".on.json", "linked")):
            path = Path(f"{json_base}{suffix}")
            doc = json.loads(path.read_text(encoding="utf-8"))
            records.extend(parse_dbt_bench_json(workload, mode, doc))
    return records


def collect_v8_suite(
    repo_root: Path,
    v8_bin: Path,
    scratch_dir: Path,
    *,
    quick: bool = False,
) -> list[MetricRecord]:
    """Run xenora-acceptance v8 and import its structured JSONL metrics."""
    scratch_dir.mkdir(parents=True, exist_ok=True)
    report_path = scratch_dir / "v8.jsonl"
    argv = [str(v8_bin), "v8", "--report", str(report_path)]
    if quick:
        argv.append("--quick")
    env = dict(os.environ)
    env["MTL_DEBUG_LAYER"] = "0"
    env["MTL_SHADER_VALIDATION"] = "0"
    res = run_measured(argv, cwd=repo_root, env=env, timeout=300.0)
    if res.returncode != 0:
        raise RuntimeError(f"xenora-acceptance v8 failed: {res.stderr.strip()[:300]}")

    records: list[MetricRecord] = []
    seen_groups_rss: set[str] = set()
    for line in report_path.read_text(encoding="utf-8").splitlines():
        if not line.strip():
            continue
        row = json.loads(line)
        if row.get("status") != "measured":
            raise RuntimeError(f"V8 metric failed: {row.get('metric')}: {row.get('error')}")
        # V8 writes summarized percentiles; preserve median as 1-point summary + full stats in extra.
        records.append(
            MetricRecord.from_samples(
                name=f"v8/{row['metric']}",
                unit=row["unit"],
                workload=row["workload"],
                warmup=int(row["warmup"]),
                samples=[float(row["median"])],
                extra={
                    "v8_n": row["n"],
                    "v8_p95": row["p95"],
                    "v8_p99": row["p99"],
                    "v8_min": row["min"],
                    "v8_max": row["max"],
                    "v8_mad": row["mad"],
                    "group_peak_footprint_kib": row["group_peak_footprint_kib"],
                },
            )
        )
        group = row["metric"].split("/", 1)[0]
        if group not in seen_groups_rss:
            seen_groups_rss.add(group)
            records.append(
                MetricRecord.from_samples(
                    name=f"v8_footprint/{group}",
                    unit="kib",
                    workload=f"V8 {group} group peak footprint",
                    samples=[float(row["group_peak_footprint_kib"])],
                )
            )
    records.append(
        MetricRecord.from_samples(
            name="v8/harness/wall",
            unit="ms",
            workload="xenora-acceptance v8 full suite wall time",
            samples=[res.wall_seconds * 1e3],
        )
    )
    return records


def collect_xenora_bench(
    repo_root: Path,
    bench_bin: Path,
    scratch_dir: Path,
    *,
    reps: int = 7,
) -> list[MetricRecord]:
    """Run xenora-bench and import its results.json timings."""
    scratch_dir.mkdir(parents=True, exist_ok=True)
    out_dir = scratch_dir / "xenora_bench"
    env = dict(os.environ)
    env["MTL_DEBUG_LAYER"] = "0"
    env["MTL_SHADER_VALIDATION"] = "0"
    res = run_measured(
        [str(bench_bin), "--reps", str(reps), "--output", str(out_dir)],
        cwd=repo_root,
        env=env,
        timeout=180.0,
    )
    if res.returncode != 0:
        raise RuntimeError(f"xenora-bench failed: {res.stderr.strip()[:300]}")
    results_files = sorted(out_dir.rglob("results.json"))
    if not results_files:
        raise RuntimeError(f"no results.json produced under {out_dir}")
    doc = json.loads(results_files[-1].read_text(encoding="utf-8"))
    records: list[MetricRecord] = []
    for fixture in doc.get("fixtures", []):
        if fixture.get("status") != "benchmarked":
            continue
        fname = fixture["name"]
        for size in fixture.get("sizes", []):
            words = size["words"]
            for stage in ("compile", "gpu", "host"):
                med_us = float(size[stage]["median"]) * 1e6
                records.append(
                    MetricRecord.from_samples(
                        name=f"metal_bench/{fname}/{words}w/{stage}",
                        unit="us",
                        workload=f"{fname} ({words} words)",
                        warmup=2,
                        samples=[med_us],
                        extra={"min_us": float(size[stage]["min"]) * 1e6, "max_us": float(size[stage]["max"]) * 1e6},
                    )
                )
    return records
