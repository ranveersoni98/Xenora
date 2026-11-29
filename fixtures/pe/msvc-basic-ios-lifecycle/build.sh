#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Usage: fixtures/pe/msvc-basic-ios-lifecycle/build.sh OUTPUT_DIRECTORY
# Original guests for the bounded Microsoft x64 basic_ios<char> lifecycle.
# CLANG and LLD_LINK may select other native ARM64 tools.
set -eu

here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
outdir=${1:?usage: build.sh OUTPUT_DIRECTORY}
mkdir -p "$outdir"
outdir=$(cd -- "$outdir" && pwd)
clang=${CLANG:-$(xcrun --find clang)}
linker=${LLD_LINK:-/opt/homebrew/opt/lld/bin/lld-link}
if [ -z "${LLD_LINK:-}" ] && [ ! -x "$linker" ]; then
    linker="$(rustc --print sysroot)/lib/rustlib/aarch64-apple-darwin/bin/rust-lld"
fi
test "$(uname -m)" = arm64
for tool in "$clang" "$linker"; do
    file -L "$tool"
    lipo -archs "$tool"
    lipo "$tool" -verify_arch arm64
    otool -L "$tool"
done

link() {
    case "${linker##*/}" in
        rust-lld) "$linker" -flavor link "$@" ;;
        *) "$linker" "$@" ;;
    esac
}

compile() {
    "$clang" --target=x86_64-pc-windows-msvc -O1 -Wall -Wextra -Werror \
        -std=c++17 -ffreestanding -fno-exceptions -fno-rtti -fno-builtin \
        -fno-stack-protector -fno-vectorize -fno-slp-vectorize "$@"
}

scratch=$(mktemp -d "${TMPDIR:-/tmp}/xenora-basic-ios-lifecycle.XXXXXX")
trap 'rm -rf "$scratch"' EXIT
cd "$scratch"

cat > msvcp.def <<'DEF'
LIBRARY msvcp140.dll
EXPORTS
    ??0?$basic_ios@DU?$char_traits@D@std@@@std@@IEAA@XZ
    ??1?$basic_ios@DU?$char_traits@D@std@@@std@@UEAA@XZ
    ?init@?$basic_ios@DU?$char_traits@D@std@@@std@@IEAAXPEAV?$basic_streambuf@DU?$char_traits@D@std@@@2@_N@Z
    ??0ios_base@std@@IEAA@XZ
    ??1ios_base@std@@UEAA@XZ
    ?rdstate@ios_base@std@@QEBAHXZ
    ?good@ios_base@std@@QEBA_NXZ
    ?bad@ios_base@std@@QEBA_NXZ
DEF
cat > kernel32.def <<'DEF'
LIBRARY kernel32.dll
EXPORTS
    ExitProcess
    GetProcessHeap
    HeapSize
DEF
cat > producer.def <<'DEF'
LIBRARY xenora_ios_producer.dll
EXPORTS
    XenoraConstructIos
DEF
cat > consumer.def <<'DEF'
LIBRARY xenora_ios_consumer.dll
EXPORTS
    XenoraConsumerState
    XenoraConsumerDestroy
DEF
for module in msvcp kernel32 producer consumer; do
    link /lib "/def:$module.def" /machine:x64 "/out:$module.lib"
done

# Single-image guests. NORMAL and BASE cover the supported lifecycle; the
# other modes are raw-abi controls for explicit refusals and memory faults.
for mode in NORMAL BASE FAULT_CONSTRUCT FAULT_INIT FAULT_DESTROY \
            UNSUPPORTED_STANDARD UNSUPPORTED_TIDY; do
    define=
    case "$mode" in
        NORMAL) ;;
        BASE) define=-DXENORA_BASE_LIFECYCLE ;;
        *) define=-DXENORA_$mode ;;
    esac
    compile $define -c "$here/guest.cpp" -o "$mode.obj"
    link /entry:entry /subsystem:console /nodefaultlib /timestamp:0 /machine:x64 \
        "/out:$outdir/basic-ios-lifecycle-$mode.exe" "$mode.obj" msvcp.lib kernel32.lib
done

# Cross-DLL package: construction in the producer, state query and destruction
# in the consumer. Each DLL binds the same exact msvcp140.dll imports.
compile -DXENORA_PRODUCER -c "$here/producer.cpp" -o producer.obj
compile -DXENORA_CONSUMER -c "$here/consumer.cpp" -o consumer.obj
compile -c "$here/entry.cpp" -o entry.obj
link /dll /noentry /nodefaultlib /timestamp:0 /machine:x64 \
    "/out:$outdir/xenora_ios_producer.dll" /implib:producer_impl.lib \
    producer.obj msvcp.lib
link /dll /noentry /nodefaultlib /timestamp:0 /machine:x64 \
    "/out:$outdir/xenora_ios_consumer.dll" /implib:consumer_impl.lib \
    consumer.obj msvcp.lib
link /entry:entry /subsystem:console /nodefaultlib /timestamp:0 /machine:x64 \
    "/out:$outdir/basic-ios-lifecycle-package.exe" entry.obj \
    producer_impl.lib consumer_impl.lib kernel32.lib
