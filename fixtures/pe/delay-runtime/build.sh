#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
set -eu
here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
outdir=${1:-"$here"}
mkdir -p "$outdir"
outdir=$(CDPATH= cd -- "$outdir" && pwd)

clang=${CLANG:-/opt/homebrew/opt/llvm/bin/clang}
linker=$(sh "$here/../../../scripts/find-win64-linker.sh")
for tool in "$clang" "$linker"; do
    case "$(file -bL "$tool")" in
        *arm64*) ;;
        *) echo "Expected native ARM64 tool: $tool" >&2; exit 1 ;;
    esac
    lipo "$tool" -verify_arch arm64
done

link() {
    case "${linker##*/}" in
        rust-lld) "$linker" -flavor link "$@" ;;
        *) "$linker" "$@" ;;
    esac
}
temp=$(mktemp -d "${TMPDIR:-/tmp}/xenora-delay-runtime.XXXXXX")
trap 'rm -rf "$temp"' EXIT
cd "$temp"

cat > provider.def <<'DEF'
LIBRARY xenora_delay.dll
EXPORTS
    DelayNamed @1
    DelayOrdinal @7 NONAME
DEF
cat > missing.def <<'DEF'
LIBRARY xenora_delay.dll
EXPORTS
    DelayNamed @1
DEF
cat > unused.def <<'DEF'
LIBRARY xenora_unused_delay.dll
EXPORTS
    DelayUnused
DEF
cat > kernel32.def <<'DEF'
LIBRARY kernel32.dll
EXPORTS
    LoadLibraryA
    GetProcAddress
    GetModuleHandleA
    GetLastError
    GetCommandLineA
    ExitProcess
DEF
link /lib /machine:x64 /def:unused.def /out:unused.lib
link /lib /machine:x64 /def:kernel32.def /out:kernel32.lib
flags="--target=x86_64-pc-windows-msvc -O1 -Wall -Wextra -Werror -ffreestanding -fno-builtin -fno-stack-protector -fno-vectorize -fno-slp-vectorize"
"$clang" $flags -c "$here/provider.c" -o provider.obj
"$clang" $flags -c "$here/consumer.c" -o consumer.obj

link /dll /entry:DllMain /nodefaultlib /dynamicbase /timestamp:0 /machine:x64 \
    /def:provider.def /implib:provider.lib "/out:$outdir/xenora_delay.dll" provider.obj
mkdir missing
link /dll /entry:DllMain /nodefaultlib /dynamicbase /timestamp:0 /machine:x64 \
    /def:missing.def /implib:missing.lib /out:missing/xenora_delay.dll provider.obj
cp missing/xenora_delay.dll "$outdir/xenora_delay_missing.dll"

link /entry:entry /subsystem:console /nodefaultlib /dynamicbase /timestamp:0 /machine:x64 \
    /delayload:xenora_delay.dll /delayload:xenora_unused_delay.dll \
    "/out:$outdir/delay-consumer.exe" consumer.obj provider.lib unused.lib kernel32.lib
chmod 644 "$outdir/xenora_delay.dll" "$outdir/xenora_delay_missing.dll" \
    "$outdir/delay-consumer.exe"
