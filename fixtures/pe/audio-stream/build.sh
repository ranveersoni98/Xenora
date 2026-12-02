#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
set -eu
here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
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
scratch=$(mktemp -d "${TMPDIR:-/tmp}/xenora-audio-stream.XXXXXX")
trap 'rm -rf "$scratch"' EXIT
cd "$scratch"
printf 'LIBRARY kernel32.dll\nEXPORTS\n    ExitProcess\n    Sleep\n    GetCurrentThreadId\n    CreateEventA\n    SetEvent\n    WaitForSingleObject\n    CloseHandle\n' > kernel32.def
link /lib /def:kernel32.def /machine:x64 /out:kernel32.lib
printf 'LIBRARY ole32.dll\nEXPORTS\n    CoInitializeEx\n    CoUninitialize\n    CoCreateInstance\n' > ole32.def
link /lib /def:ole32.def /machine:x64 /out:ole32.lib
link /lib /def:"$here/../xaudio2_9.def" /machine:x64 /out:xaudio2_9.lib
arch -arm64 "$clang" --target=x86_64-pc-windows-msvc -std=c++17 -O1 -Wall -Wextra -Werror -ffreestanding -fno-builtin -fno-stack-protector -fno-rtti -fno-exceptions -fno-vectorize -fno-slp-vectorize -c "$here/entry.cpp" -o guest.obj
arch -arm64 "$clang" --target=x86_64-pc-windows-msvc -std=c17 -O1 -Wall -Wextra -Werror -ffreestanding -fno-builtin -c "$here/../xaudio2-fltused.c" -o support.obj
link /entry:entry /subsystem:console /nodefaultlib /timestamp:0 /machine:x64 /out:audio-stream.exe guest.obj support.obj kernel32.lib ole32.lib xaudio2_9.lib
if [ "${1:-}" = --check ]; then
    cmp audio-stream.exe "$here/audio-stream.exe"
else
    install -m 0644 audio-stream.exe "$here/audio-stream.exe"
fi
