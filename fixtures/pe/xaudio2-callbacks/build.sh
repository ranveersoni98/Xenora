#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
set -eu
here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
if [ "${1:-}" = --check ]; then
    check_dir=$(mktemp -d "${TMPDIR:-/tmp}/xenora-xaudio2-callbacks-check.XXXXXX")
    trap 'rm -rf "$check_dir"' EXIT
    # These four PE variants are built on demand by the integration test.
    # Verify their bytes agree across independent builds without committing
    # generated executable artifacts.
    for variant in offline native error timing; do
        sh "$here/build.sh" "$check_dir/first-$variant" "$variant"
        sh "$here/build.sh" "$check_dir/second-$variant" "$variant"
        cmp "$check_dir/first-$variant/xaudio2-callbacks.exe" "$check_dir/second-$variant/xaudio2-callbacks.exe"
        printf '%s callback PE is reproducible\n' "$variant"
    done
    exit 0
fi
clang=${CLANG:-/opt/homebrew/opt/llvm/bin/clang}
if [ -z "${CLANG:-}" ] && [ ! -x "$clang" ]; then
    clang=$(xcrun --find clang)
fi
linker=$(sh "$here/../../../scripts/find-win64-linker.sh")
for tool in "$clang" "$linker"; do
    [ -x "$tool" ] && lipo "$tool" -verify_arch arm64 || {
        echo "Native ARM64 tool required: $tool" >&2
        exit 1
    }
done
link() {
    case "${linker##*/}" in
        rust-lld) arch -arm64 "$linker" -flavor link "$@" ;;
        *) arch -arm64 "$linker" "$@" ;;
    esac
}
out=$(mkdir -p "$1" && CDPATH= cd -- "$1" && pwd)
case "${2:-}" in
    native) set -- -DXENORA_NATIVE_TIMING ;;
    error) set -- -DXENORA_ERROR_CASE ;;
    timing) set -- -DXENORA_OPERATION_TIMING ;;
    *) set -- ;;
esac
scratch=$(mktemp -d "${TMPDIR:-/tmp}/xenora-xaudio2-callbacks.XXXXXX")
trap 'rm -rf "$scratch"' EXIT
cd "$scratch"
printf 'LIBRARY kernel32.dll\nEXPORTS\n    ExitProcess\n    Sleep\n    GetCurrentThreadId\n    CreateEventA\n    SetEvent\n    WaitForSingleObject\n    CloseHandle\n    VirtualAlloc\n    VirtualFree\n' > kernel32.def
link /lib /def:kernel32.def /machine:x64 /out:kernel32.lib
link /lib /def:"$here/../xaudio2_9.def" /machine:x64 /out:xaudio2_9.lib
arch -arm64 "$clang" --target=x86_64-pc-windows-msvc -std=c17 -O1 -Wall -Wextra -Werror -ffreestanding -fno-builtin -fno-stack-protector -fno-vectorize -fno-slp-vectorize "$@" -c "$here/entry.c" -o guest.obj
arch -arm64 "$clang" --target=x86_64-pc-windows-msvc -std=c17 -O1 -Wall -Wextra -Werror -ffreestanding -fno-builtin -c "$here/../xaudio2-fltused.c" -o support.obj
link /entry:entry /subsystem:console /nodefaultlib /timestamp:0 /machine:x64 /out:xaudio2-callbacks.exe guest.obj support.obj kernel32.lib xaudio2_9.lib
install -m 0644 xaudio2-callbacks.exe "$out/xaudio2-callbacks.exe"
