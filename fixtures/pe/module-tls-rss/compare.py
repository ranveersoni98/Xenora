# SPDX-License-Identifier: GPL-3.0-or-later
"""Measure peak resident bytes for release initial-module TLS preparation."""

import argparse
import csv
import hashlib
import json
import os
import platform
import statistics
import subprocess
import sys
import time
from pathlib import Path


HERE = Path(__file__).resolve().parent
TARGET = "aarch64-apple-darwin"
RUN_ORDER = ("baseline", "candidate", "candidate", "baseline") * 2


def checked_output(*command, cwd=None):
    return subprocess.check_output(command, cwd=cwd, text=True).strip()


def clean_revision(checkout):
    if Path(checked_output("git", "rev-parse", "--show-toplevel", cwd=checkout)).resolve() != checkout:
        raise ValueError(f"use the root of a Git worktree: {checkout}")
    if checked_output("git", "status", "--porcelain", cwd=checkout):
        raise ValueError(f"worktree has pending changes: {checkout}")
    return checked_output("git", "rev-parse", "HEAD", cwd=checkout)


def native_details(executable, log):
    architectures = checked_output("lipo", "-archs", executable).split()
    native_architecture = next((arch for arch in ("arm64", "arm64e") if arch in architectures), None)
    if native_architecture is None:
        raise ValueError(f"executable has no native ARM64 slice: {executable}")
    for command in (
        ("file", "-L", executable),
        ("lipo", "-archs", executable),
        ("lipo", "-verify_arch", native_architecture, executable),
        ("otool", "-L", executable),
    ):
        subprocess.run(command, stdout=log, stderr=log, check=True)


def build_probe(checkout, directory, native_log):
    directory.mkdir()
    messages = directory / "cargo-artifacts.jsonl"
    diagnostics = directory / "build.log"
    with messages.open("w") as artifacts, diagnostics.open("w") as errors:
        subprocess.run(
            ["cargo", "build", "--locked", "--release", "--target", TARGET,
             "--target-dir", directory / "target", "--jobs", "2", "-p", "xenora-loader",
             "--message-format=json-render-diagnostics"],
            cwd=checkout, stdout=artifacts, stderr=errors, check=True,
        )

    candidates = set()
    dependencies = set()
    for line in messages.read_text().splitlines():
        message = json.loads(line)
        if message["reason"] != "compiler-artifact":
            continue
        libraries = {Path(file) for file in message["filenames"] if file.endswith(".rlib")}
        dependencies.update(library.parent for library in libraries)
        if message["target"]["name"] == "xenora_loader":
            candidates.update(libraries)
    if len(candidates) != 1:
        raise RuntimeError(f"expected one release loader library in {messages}")
    loader, = candidates

    executable = directory / "tls-rss-probe"
    command = ["rustc", "--edition", "2024", "--target", TARGET,
               "-C", "opt-level=3", "-C", "lto=thin", "--extern", f"xenora_loader={loader}"]
    for dependency in sorted(dependencies):
        command.extend(("-L", f"dependency={dependency}"))
    command.extend((HERE / "probe.rs", "-o", executable))
    with diagnostics.open("a") as errors:
        subprocess.run(command, cwd=checkout, stdout=errors, stderr=errors, check=True)
    native_details(executable, native_log)
    with loader.open("rb") as library:
        digest = hashlib.file_digest(library, "sha256").hexdigest()
    return executable, digest


def measure(executable, image, payload_mib, mode, directory, trial):
    stdout = directory / f"{trial}.out"
    stderr = directory / f"{trial}.stderr"
    command = [executable, image, str(payload_mib), mode]
    with stdout.open("wb") as output, stderr.open("wb") as errors:
        with subprocess.Popen(command, stdout=output, stderr=errors) as process:
            deadline = time.monotonic() + 30
            while True:
                pid, status, usage = os.wait4(process.pid, os.WNOHANG)
                if pid:
                    # wait4 has already reaped the process.
                    process.returncode = os.waitstatus_to_exitcode(status)
                    break
                if time.monotonic() >= deadline:
                    process.kill()
                    raise subprocess.TimeoutExpired(command, 30)
                time.sleep(0.01)
    resource_log = directory / f"{trial}.rusage.json"
    resource_log.write_text(json.dumps({"exit_code": process.returncode,
                                        "ru_maxrss": usage.ru_maxrss}) + "\n")
    expected = f"correct payload_mib={payload_mib} tls={str(mode == 'tls').lower()}\n".encode()
    if process.returncode or stdout.read_bytes() != expected:
        raise ValueError(f"failed correctness check: {stdout} and {stderr}")
    if usage.ru_maxrss <= 0:
        raise ValueError(f"missing or invalid peak RSS: {resource_log}")
    return usage.ru_maxrss


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("baseline", type=Path, help="clean baseline worktree")
    parser.add_argument("candidate", type=Path, help="clean candidate worktree")
    parser.add_argument("output", type=Path, help="new output directory under ignored artifacts")
    options = parser.parse_args()
    if sys.platform != "darwin" or platform.machine() != "arm64":
        parser.error("run with native ARM64 Python on macOS")

    checkouts = {"baseline": options.baseline.resolve(), "candidate": options.candidate.resolve()}
    revisions = {variant: clean_revision(checkout) for variant, checkout in checkouts.items()}
    output = options.output.resolve()
    output.mkdir(parents=True)
    images = output / "images"
    images.mkdir()
    with (output / "image-build.log").open("w") as log:
        subprocess.run(["sh", HERE / "build-images.sh", images], stdout=log, stderr=log, check=True)

    metadata = {"target": TARGET, "macos": platform.mac_ver()[0], "revisions": revisions,
                "images": {}, "loaders": {}}
    for mode in ("tls", "no-tls"):
        image = images / f"{mode}.exe"
        metadata["images"][image.name] = hashlib.sha256(image.read_bytes()).hexdigest()

    executables = {}
    with (output / "native.log").open("w") as log:
        native_details(Path(sys.executable).resolve(), log)
        for variant, checkout in checkouts.items():
            executables[variant], digest = build_probe(checkout, output / variant, log)
            metadata["loaders"][variant] = {"sha256": digest, "rustc": checked_output("rustc", "-vV", cwd=checkout)}
    (output / "metadata.json").write_text(json.dumps(metadata, indent=2) + "\n")

    samples = output / "samples"
    samples.mkdir()
    rows = []
    for payload_mib in (0, 32, 96):
        for mode in ("tls", "no-tls"):
            readings = {variant: [] for variant in checkouts}
            for position, variant in enumerate(RUN_ORDER, 1):
                trial = f"{payload_mib}-{mode}-{position}-{variant}"
                peak = measure(executables[variant], images / f"{mode}.exe", payload_mib, mode, samples, trial)
                readings[variant].append(peak)
            rows.append((payload_mib, mode, statistics.median(readings["baseline"]),
                         statistics.median(readings["candidate"])))

    for variant, checkout in checkouts.items():
        if clean_revision(checkout) != revisions[variant]:
            raise ValueError(f"revision changed during the measurement: {checkout}")
    with (output / "summary.tsv").open("w", newline="") as summary:
        writer = csv.writer(summary, delimiter="\t", lineterminator="\n")
        writer.writerow(("payload_mib", "image", "baseline_median_peak_rss_bytes", "candidate_median_peak_rss_bytes"))
        writer.writerows(rows)
    print(output / "summary.tsv")


if __name__ == "__main__":
    main()
