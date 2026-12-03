#!/usr/bin/env python3
"""Summarize observations in a Xenora trace; absence of evidence stays null."""
import argparse
import json
import re
from pathlib import Path

ACTIVATE = re.compile(r"\[com-activate\] clsid=\{([^}]+)\} iid=\{([^}]+)\} context=(0x[0-9a-fA-F]+)")
RETURN = re.compile(r"\[service-leave\] result=Ok\(\(\)\) rax=(0x[0-9a-fA-F]+)")
EXIT = re.compile(r"trace stage=exit entry_steps=(\d+) exit=(.*)$")
GRAPHICS = re.compile(r"trace graphics backend=(\S+) frames=(\d+) last_draws=(\d+) width=(\d+) height=(\d+)")
MAX_GROUPS = 1024


def summarize(lines):
    report = {"entry_steps": None, "exit_reason": None, "graphics": None,
              "com_activations": [], "com_groups_truncated": False,
              "runtime_initialized": None, "presented_frames": None}
    groups = {}
    pending = None
    for line in lines:
        match = ACTIVATE.search(line)
        if match:
            pending = (match[1].lower(), match[2].lower(), match[3].lower())
            continue
        if pending and line.startswith("[service-enter]"):
            pending = None
        match = RETURN.search(line)
        if pending and match:
            key = (*pending, match[1].lower())
            if key in groups:
                groups[key] += 1
            elif len(groups) < MAX_GROUPS:
                groups[key] = 1
            else:
                report["com_groups_truncated"] = True
            pending = None
        match = EXIT.search(line)
        if match:
            report["entry_steps"] = int(match[1])
            report["exit_reason"] = match[2].strip()
        match = GRAPHICS.search(line)
        if match:
            report["graphics"] = dict(zip(("backend", "frames", "last_draws", "width", "height"),
                                          (match[1], *(int(v) for v in match.groups()[1:]))))
    report["com_activations"] = [dict(clsid=k[0], iid=k[1], context=k[2], hresult=k[3], count=v)
                                 for k, v in sorted(groups.items())]
    return report


def read_trace(path):
    with path.open(encoding="utf-8", errors="replace") as stream:
        return summarize(stream)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("trace", type=Path)
    parser.add_argument("--baseline", type=Path)
    args = parser.parse_args()
    result = read_trace(args.trace)
    if args.baseline:
        baseline = read_trace(args.baseline)
        current_steps, baseline_steps = result["entry_steps"], baseline["entry_steps"]
        result["baseline"] = {"entry_steps": baseline_steps,
                              "entry_steps_delta": (current_steps - baseline_steps
                                                    if current_steps is not None and baseline_steps is not None
                                                    else None)}
    print(json.dumps(result, indent=2))


if __name__ == "__main__":
    main()
