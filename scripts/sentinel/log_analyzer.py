#!/usr/bin/env python3
"""SKYFALL V74 Sentinel structured log analyzer.

Streams a Xenora log line by line (never loads the whole file), classifies
failures, deduplicates repeated failures by normalized shape, identifies
the final execution stage, and emits versioned JSON plus a Markdown summary.
Complements scripts/phoenix_trace_summary.py, whose exit/graphics extraction
is reused here for the trace-specific fields.

Classification rules are deliberately conservative: pipeline creation or a
presentation counter alone never counts as successful GPU execution.
"""
import argparse
import importlib.util
import json
import re
import sys
from collections import Counter
from pathlib import Path

SCHEMA_VERSION = 1
# Hard bounds so marker-heavy logs (millions of relevant lines) stay
# memory-bounded: trace-marker lines retained for the reused summarizer,
# and distinct normalized failure signatures retained per analyzer run.
MAX_TRACE_LINES = 200_000
MAX_SIGNATURES = 10_000

HOME_PATH = re.compile(r"/(?:Users|home)/[^/\s:'\"]+")
HEX = re.compile(r"0x[0-9a-fA-F]+")
NUMBERS = re.compile(r"\b\d{4,}\b")
# IRONHEART V1 (§18): credential-shaped values must never reach a signature
# example or a rendered report, even from authored/simulated logs.
SECRET_VALUE = re.compile(
    r"(?P<key>[\"']?\b(?:token|password|passwd|secret|api[_-]?key|authorization|cookie|credential)\b[\"']?)"
    r"\s*[:=]\s*(?:\"[^\"]*\"|'[^']*'|\S+)",
    re.I,
)
BEARER_VALUE = re.compile(r"\bBearer\s+\S+", re.I)
# URL userinfo: scheme://user:password@host — the password must not survive
# just because it is embedded in a URL rather than a key=value pair.
URL_USERINFO = re.compile(r"(://[^/\s:'\"@]+:)[^/\s@\"']+@", re.I)


def redact_secrets(line):
    # Bearer first: the generic key=value substitution would otherwise
    # consume only the word "Bearer" after "Authorization:", leaving the
    # actual token in the redacted line.
    line = BEARER_VALUE.sub("Bearer [REDACTED]", line)
    line = URL_USERINFO.sub(r"\1[REDACTED]@", line)
    return SECRET_VALUE.sub(lambda m: f"{m.group('key')}=[REDACTED]", line)

# Ordered stage markers: later entries are considered further along.
STAGE_MARKERS = [
    (re.compile(r"\[startup\]|run_synthetic_startup|Starting guest"), "startup"),
    (re.compile(r"\[service-enter\]|service call"), "service_dispatch"),
    (re.compile(r"\[PHOENIX-V44-PSO\]|CreatePipelineState|pipeline"), "pipeline"),
    (re.compile(r"Present|present"), "presentation"),
    (re.compile(r"trace stage=exit|xenora-startup|ProcessExit"), "exit"),
]

# IRONHEART V1 (§18) diagnostic categories. First match wins, so specific
# categories precede the generic service_error/io_error buckets. Patterns
# stay conservative single-line markers; unclassified lines are counted in
# `lines` only and never promoted to a failure category.
CATEGORIES = [
    ("panic", re.compile(r"panicked at|thread '.*' panicked|Rust panic")),
    ("memory_fault", re.compile(r"MemoryFault|UnmappedAddress|segfault|SIGSEGV|SIGBUS")),
    ("unsupported_service", re.compile(r"IllegalInstruction\(0xfe\)|Unsupported Host Service|E_NOTIMPL|0x80004001", re.I)),
    ("timeout_or_budget", re.compile(r"budget|timeout|timed out|deadline exceeded", re.I)),
    ("cancellation", re.compile(r"E_ABORT|\bcancel+ed\b|\bcancel+ing\b|operation aborted", re.I)),
    ("configuration", re.compile(r"InvalidConfig|invalid configuration|configuration (error|invalid|failed)|XENORA_[A-Z0-9_]+ must be", re.I)),
    ("image_admission", re.compile(r"PeError::|InvalidHeaderSize|image admission|not an AMD64 PE|PE32\+.*(invalid|rejected|refused)", re.I)),
    ("initialization", re.compile(r"initialization (failed|error)|failed to initialize|startup (failed|error)", re.I)),
    ("decode_failure", re.compile(r"decode.*(error|fail|unsupported)|UnsupportedOpcode|UnsupportedForm", re.I)),
    ("cpu_execution", re.compile(r"execution fault|CpuFault|DBT.*(fail|error)|interpreter.*(fail|error)", re.I)),
    ("audio", re.compile(r"CoreAudio.*(fail|error|unavailable|could not)|audio.*(fail|error|unavailable)|XAudio2.*(fail|error)|WASAPI.*(fail|error)|DeviceInvalidated", re.I)),
    ("resource_lifetime", re.compile(r"stale[- ](handle|resource)|InvalidResourceHandle|double[- ](release|free)|use[- ]after[- ](free|release)", re.I)),
    ("synchronization", re.compile(r"deadlock|PoisonedLock|lock.*poison|synchronization (fail|error)", re.I)),
    ("shutdown", re.compile(r"shutdown (fail|error|incomplete)|failed to (close|stop|finish|shut)", re.I)),
    ("graphics_rejection", re.compile(r"\[PHOENIX-[^\]]*(REJECT|FAIL)|pipeline.*reject|derived-pointer", re.I)),
    ("service_error", re.compile(r"HRESULT.*0x[0-9a-fA-F]{8}|0x[0-9a-fA-F]{8}.*(fail|error)", re.I)),
    # Filesystem failures (including save storage) share the historical
    # io_error key so baseline comparisons across versions stay stable.
    ("io_error", re.compile(r"I/O error|storage I/O|PermissionDenied|NotFound.*save|filesystem.*(error|fail)|save.*(error|failed)|No space left", re.I)),
]


def redact(line):
    return redact_secrets(HOME_PATH.sub("~", line)).rstrip("\n")


def normalize(line):
    line = redact_secrets(HOME_PATH.sub("~", line))
    line = HEX.sub("0x#", line)
    line = NUMBERS.sub("#", line)
    return line.strip()[:200]


def classify(line):
    for name, pattern in CATEGORIES:
        if pattern.search(line):
            return name
    return None


def stage_of(line):
    found = None
    for pattern, stage in STAGE_MARKERS:
        if pattern.search(line):
            found = stage
    return found


def trace_summary(lines):
    """Reuse the existing Phoenix trace summarizer when present."""
    helper = Path(__file__).resolve().parent.parent / "phoenix_trace_summary.py"
    if not helper.exists():
        return {}
    spec = importlib.util.spec_from_file_location("phoenix_trace_summary", helper)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module.summarize(lines)


def analyze(lines):
    categories = {}
    normalized_counts = Counter()
    examples = {}
    final_stage = None
    line_count = 0
    trace_truncated = False
    signatures_truncated = False
    # Trace summarizer consumes an iterable once; keep only lines that can
    # match its patterns so very large logs are never fully buffered, and
    # stop retaining them entirely once the cap is reached.
    buffered_for_trace = []
    trace_markers = ("[com-activate]", "[service-leave]", "[service-enter]",
                     "trace stage=exit", "trace graphics")
    for line in lines:
        line_count += 1
        if any(marker in line for marker in trace_markers):
            if len(buffered_for_trace) < MAX_TRACE_LINES:
                buffered_for_trace.append(line)
            else:
                trace_truncated = True
        stage = stage_of(line)
        if stage:
            final_stage = stage
        category = classify(line)
        if category:
            key = normalize(line)
            signature = (category, key)
            entry = categories.setdefault(category, {"count": 0, "unique_signatures": set()})
            entry["count"] += 1
            if signature in normalized_counts:
                normalized_counts[signature] += 1
            elif len(normalized_counts) < MAX_SIGNATURES:
                normalized_counts[signature] = 1
                examples[signature] = key
                entry["unique_signatures"].add(key)
            else:
                signatures_truncated = True
    trace = trace_summary(buffered_for_trace)
    top = [
        {"category": category, "count": count, "example": examples[(category, key)]}
        for (category, key), count in normalized_counts.most_common(20)
    ]
    return {
        "schema_version": SCHEMA_VERSION,
        "lines": line_count,
        "trace_truncated": trace_truncated,
        "signatures_truncated": signatures_truncated,
        "final_stage": final_stage,
        "exit_reason": trace.get("exit_reason"),
        "trace_graphics": trace.get("graphics"),
        "presented_frames": trace.get("presented_frames"),
        "categories": {
            name: {"count": data["count"], "unique_signatures": len(data["unique_signatures"])}
            for name, data in sorted(categories.items())
        },
        "top_repeated_failures": top,
    }


def compare_summaries(baseline, current):
    introduced = {}
    resolved = {}
    for name in sorted(set(baseline["categories"]) | set(current["categories"])):
        old = baseline["categories"].get(name, {}).get("count", 0)
        new = current["categories"].get(name, {}).get("count", 0)
        if new > old:
            introduced[name] = {"baseline": old, "current": new}
        elif old > new:
            resolved[name] = {"baseline": old, "current": new}
    # Signature-level diff over the retained top repeated failures: a
    # category count can stay flat while one signature replaces another.
    def signatures(summary):
        result = {}
        for entry in summary.get("top_repeated_failures", []):
            result[(entry["category"], entry["example"])] = entry["count"]
        return result

    base_sigs = signatures(baseline)
    current_sigs = signatures(current)
    introduced_sigs = {
        f"{category}: {example}": {"baseline": base_sigs.get((category, example), 0), "current": count}
        for (category, example), count in sorted(current_sigs.items())
        if count > base_sigs.get((category, example), 0)
    }
    resolved_sigs = {
        f"{category}: {example}": {"baseline": count, "current": current_sigs.get((category, example), 0)}
        for (category, example), count in sorted(base_sigs.items())
        if count > current_sigs.get((category, example), 0)
    }
    return {
        "schema_version": SCHEMA_VERSION,
        "introduced_or_increased": introduced,
        "resolved_or_decreased": resolved,
        "introduced_signatures": introduced_sigs,
        "resolved_signatures": resolved_sigs,
        "baseline_final_stage": baseline.get("final_stage"),
        "current_final_stage": current.get("final_stage"),
    }


def render_markdown(summary):
    lines = [
        "# Xenora log analysis (Sentinel)",
        "",
        f"- Lines analyzed: {summary['lines']}",
        f"- Final stage: {summary['final_stage'] or 'unknown'}",
        f"- Exit reason: {summary['exit_reason'] or 'unknown'}",
        "",
        "## Failure categories",
        "",
        "| Category | Occurrences | Unique signatures |",
        "| --- | ---: | ---: |",
    ]
    for name, data in summary["categories"].items():
        lines.append(f"| {name} | {data['count']} | {data['unique_signatures']} |")
    if not summary["categories"]:
        lines.append("| (none) | 0 | 0 |")
    lines.append("")
    lines.append("## Most repeated failures")
    lines.append("")
    for item in summary["top_repeated_failures"][:10]:
        lines.append(f"- `{item['category']}` ×{item['count']}: `{item['example']}`")
    lines.append("")
    return "\n".join(lines)


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("log", type=Path)
    parser.add_argument("--json", type=Path, help="write versioned JSON summary here")
    parser.add_argument("--compare", type=Path, help="compare against this baseline log")
    args = parser.parse_args(argv)
    with args.log.open(encoding="utf-8", errors="replace") as stream:
        summary = analyze(stream)
    if args.compare:
        with args.compare.open(encoding="utf-8", errors="replace") as stream:
            baseline = analyze(stream)
        print(json.dumps(compare_summaries(baseline, summary), indent=1, sort_keys=True))
    elif args.json:
        args.json.write_text(json.dumps(summary, indent=1, sort_keys=True) + "\n", encoding="utf-8")
        print(f"wrote {args.json}")
    else:
        print(render_markdown(summary))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
