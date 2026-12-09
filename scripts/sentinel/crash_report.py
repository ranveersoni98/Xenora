#!/usr/bin/env python3
"""Build a sanitized, structured Xenora crash report from a log.

Combines Sentinel log analysis with an allowlisted subset of a
`xenora doctor --json` report. Input paths supplied by the user never
appear in the output: home-directory components are redacted, and only
fact keys on the allowlist below are copied from Doctor output. Nothing
is uploaded anywhere; the report is written only where `--output` says.
"""
import argparse
import json
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from log_analyzer import analyze, redact  # noqa: E402

SCHEMA_VERSION = 1
DOCTOR_FACT_ALLOWLIST = (
    "xenora_version", "target", "build_architecture", "macos_release",
    "macos_build", "cpu_brand", "physical_memory_bytes", "logical_cpu_cores",
    "performance_cores", "efficiency_cores", "swap_used_mib",
    "memory_pressure_level", "metal_backend", "metal_default_device",
    "metal_has_unified_memory", "metal_is_low_power",
    "metal_supports_raytracing", "metal_argument_buffers_support",
    "metal_recommended_working_set_bytes", "metal_max_buffer_length",
    "audio_backend_configured", "audio_interpolation_configured",
)


def build_report(log_lines, doctor=None):
    summary = analyze(log_lines)
    facts = {}
    if doctor:
        source = doctor.get("facts", {})
        for key in DOCTOR_FACT_ALLOWLIST:
            if key in source:
                facts[key] = source[key]
    return {
        "schema_version": SCHEMA_VERSION,
        "kind": "xenora-crash-report",
        "exit_reason": summary["exit_reason"],
        "final_stage": summary["final_stage"],
        "presented_frames": summary["presented_frames"],
        "failure_categories": summary["categories"],
        "top_repeated_failures": summary["top_repeated_failures"],
        "doctor_facts": facts,
    }


def render_markdown(report):
    lines = [
        "# Xenora crash report (Sentinel)",
        "",
        f"- Exit reason: {report['exit_reason'] or 'unknown'}",
        f"- Final stage: {report['final_stage'] or 'unknown'}",
        "",
        "## Doctor facts",
        "",
    ]
    for key, value in report["doctor_facts"].items():
        lines.append(f"- `{key}`: {value}")
    if not report["doctor_facts"]:
        lines.append("- (no Doctor JSON supplied)")
    lines += ["", "## Failure categories", "", "| Category | Occurrences |", "| --- | ---: |"]
    for name, data in report["failure_categories"].items():
        lines.append(f"| {name} | {data['count']} |")
    lines.append("")
    return "\n".join(lines)


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("log", type=Path)
    parser.add_argument("--doctor-json", type=Path, help="output of `xenora doctor --json`")
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--format", choices=("json", "markdown"), default="json")
    args = parser.parse_args(argv)
    doctor = None
    if args.doctor_json:
        doctor = json.loads(args.doctor_json.read_text(encoding="utf-8"))
    with args.log.open(encoding="utf-8", errors="replace") as stream:
        report = build_report(stream, doctor)
    if args.format == "json":
        args.output.write_text(json.dumps(report, indent=1, sort_keys=True) + "\n", encoding="utf-8")
    else:
        args.output.write_text(render_markdown(report), encoding="utf-8")
    print("crash report written; review it before sharing")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
