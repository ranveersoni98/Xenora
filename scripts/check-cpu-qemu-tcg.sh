#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
set -eu

cd "$(dirname "$0")/.."
if [ "$(uname -s):$(uname -m)" != Darwin:arm64 ]; then
    printf 'This optional check requires native macOS ARM64.\n' >&2
    exit 1
fi

qemu=$(command -v "${QEMU_SYSTEM_X86_64:-qemu-system-x86_64}") || {
    printf 'Set QEMU_SYSTEM_X86_64 to a native qemu-system-x86_64 executable.\n' >&2
    exit 1
}
clang=$(command -v "${LLVM_CLANG:-clang}") || {
    printf 'Set LLVM_CLANG to a native Clang executable.\n' >&2
    exit 1
}
objcopy=$(command -v "${LLVM_OBJCOPY:-llvm-objcopy}") || {
    printf 'Set LLVM_OBJCOPY to a native llvm-objcopy executable.\n' >&2
    exit 1
}
linker=${RUST_LLD:-"$(rustc --print sysroot)/lib/rustlib/aarch64-apple-darwin/bin/rust-lld"}
tools=scripts/check-native-tool.sh
fixtures=tests/qa/qemu-tcg

mkdir -p artifacts/qemu-tcg
run_dir=$(mktemp -d "$PWD/artifacts/qemu-tcg/run.XXXXXX")
printf 'Evidence directory %s\n' "$run_dir"
{
    git rev-parse HEAD
    sw_vers
    uname -m
    sysctl -n machdep.cpu.brand_string 2>/dev/null || printf "Host CPU model unavailable.\n"
    rustc -vV
} > "$run_dir/host.log"
for tool in "$qemu" "$clang" "$linker" "$objcopy"; do
    sh "$tools" "$tool"
done > "$run_dir/native-tools.log"

for source in boot adc_cases; do
    arch -arm64 "$clang" --target=i386-unknown-linux-gnu -c "$fixtures/$source.S" -o "$run_dir/$source.o"
done
arch -arm64 "$linker" -flavor gnu -m elf_i386 -T "$fixtures/boot.ld" -o "$run_dir/boot.elf" \
    "$run_dir/boot.o" "$run_dir/adc_cases.o"
arch -arm64 "$objcopy" --dump-section ".text.adc_cases=$run_dir/adc-cases.bin" \
    "$run_dir/boot.elf" "$run_dir/objcopy-output.elf"

python3 - "$qemu" "$run_dir" "$tools" <<'PY'
import os
from pathlib import Path
import re
import shlex
import subprocess
import sys

qemu, output, audit = sys.argv[1:]
evidence = Path(output)
prefix = ["arch", "-arm64", qemu]
version = subprocess.run([*prefix, "--version"], capture_output=True, check=True, text=True, timeout=10)
(evidence / "qemu-version.log").write_text(version.stdout)
print(version.stdout.splitlines()[0])

command = [
    "arch", "-arm64", "/usr/bin/env", "DYLD_PRINT_LIBRARIES=1", qemu,
    "-accel", "tcg", "-machine", "pc-q35-8.2", "-cpu", "qemu64", "-m", "32M",
    "-no-user-config", "-nodefaults", "-nic", "none",
    "-display", "none", "-serial", "none", "-monitor", "none", "-no-reboot",
    "-kernel", str(evidence / "boot.elf"),
    "-debugcon", f"file:{evidence / 'qemu-records.bin'}",
    "-device", "isa-debug-exit,iobase=0xf4,iosize=0x04",
]
if data_dir := os.environ.get("XENORA_QEMU_DATA_DIR"):
    command.extend(["-L", data_dir])
(evidence / "qemu-command.log").write_text(shlex.join(command) + "\n")

with (evidence / "qemu.log").open("w") as log:
    result = subprocess.run(command, stdout=log, stderr=subprocess.STDOUT, timeout=15)
if result.returncode != 33:
    sys.exit(f"QEMU guest did not signal completion. Exit {result.returncode}; see {log.name}.")

# dyld reports the resolved paths, including dependencies loaded from @rpath.
loaded = {
    Path(path).resolve()
    for path in re.findall(r"^dyld\[\d+\]: <[^>]+> (/.*)$", (evidence / "qemu.log").read_text(), re.M)
}
if Path(qemu).resolve() not in loaded:
    sys.exit("QEMU dynamic library trace is missing.")
with (evidence / "qemu-native-libraries.log").open("w") as log:
    for library in sorted(loaded):
        if str(library).startswith(("/System/Library/", "/usr/lib/")):
            print(library, "(Apple system image)", file=log, flush=True)
        else:
            subprocess.run(["sh", audit, library], stdout=log, stderr=subprocess.STDOUT, check=True)
PY

shasum -a 256 "$run_dir/boot.elf" "$run_dir/adc-cases.bin" "$run_dir/qemu-records.bin" \
    > "$run_dir/sha256.log"
export XENORA_QEMU_TCG_ARTIFACTS="$run_dir"
cargo test --locked --target aarch64-apple-darwin -j2 -p xenora-loader --test cpu_qemu_tcg \
    -- --ignored --nocapture > "$run_dir/cpu-comparison.log" 2>&1 || {
    cat "$run_dir/cpu-comparison.log"
    exit 1
}
cat "$run_dir/cpu-comparison.log"
