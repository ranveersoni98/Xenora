#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Usage: fixtures/pe/msvc-basic-ostream-lifecycle/build.sh OUTPUT_DIRECTORY
# Original guests for the bounded Microsoft x64 basic_ostream<char> lifecycle.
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
        -fno-stack-protector -fno-vectorize -fno-slp-vectorize -I "$here" "$@"
}

scratch=$(mktemp -d "${TMPDIR:-/tmp}/xenora-basic-ostream-lifecycle.XXXXXX")
trap 'rm -rf "$scratch"' EXIT
cd "$scratch"

# Every runtime export a compiled caller may reach. The deleting destructor is
# not among them: callers reach it only through the object's virtual table.
cat > msvcp.def <<'DEF'
LIBRARY msvcp140.dll
EXPORTS
    ??0?$basic_ostream@DU?$char_traits@D@std@@@std@@QEAA@PEAV?$basic_streambuf@DU?$char_traits@D@std@@@1@_N@Z
    ??1?$basic_ostream@DU?$char_traits@D@std@@@std@@UEAA@XZ
    ??_D?$basic_ostream@DU?$char_traits@D@std@@@std@@QEAAXXZ
    ??_8?$basic_ostream@DU?$char_traits@D@std@@@std@@7B@ DATA
    ?write@?$basic_ostream@DU?$char_traits@D@std@@@std@@QEAAAEAV12@PEBD_J@Z
    ?flush@?$basic_ostream@DU?$char_traits@D@std@@@std@@QEAAAEAV12@XZ
    ??0?$basic_ios@DU?$char_traits@D@std@@@std@@IEAA@XZ
    ??1?$basic_ios@DU?$char_traits@D@std@@@std@@UEAA@XZ
DEF
cat > kernel32.def <<'DEF'
LIBRARY kernel32.dll
EXPORTS
    ExitProcess
    GetProcessHeap
    HeapSize
DEF
cat > ucrtbase.def <<'DEF'
LIBRARY ucrtbase.dll
EXPORTS
    malloc
    free
DEF
cat > producer.def <<'DEF'
LIBRARY xenora_ostream_producer.dll
EXPORTS
    XenoraMakeOstream
DEF
cat > consumer.def <<'DEF'
LIBRARY xenora_ostream_consumer.dll
EXPORTS
    XenoraUseOstream
    XenoraDeleteOstream
DEF
for module in msvcp kernel32 ucrtbase; do
    link /lib "/def:$module.def" /machine:x64 "/out:$module.lib"
done
compile -c "$here/support.cpp" -o support.obj

# The compiled lifecycle guest at two optimization levels. At -O1 clang emits
# the virtual-base destructor locally from the imported destructors; at -O0 it
# calls the runtime's virtual-base destructor export instead.
for level in O1 O0; do
    compile "-$level" -c "$here/guest.cpp" -o "guest-$level.obj"
    link /entry:entry /subsystem:console /nodefaultlib /timestamp:0 /machine:x64 \
        "/out:$outdir/basic-ostream-lifecycle-NORMAL-$level.exe" "guest-$level.obj" \
        support.obj msvcp.lib kernel32.lib ucrtbase.lib
done

# Raw-ABI controls for memory faults and explicit refusals.
for mode in FAULT_CONSTRUCT FAULT_DERIVED FAULT_DESTROY UNSUPPORTED_STANDARD \
            UNSUPPORTED_TIDY UNSUPPORTED_ARRAY_DELETE; do
    compile "-DXENORA_$mode" -c "$here/controls.cpp" -o "$mode.obj"
    link /entry:entry /subsystem:console /nodefaultlib /timestamp:0 /machine:x64 \
        "/out:$outdir/basic-ostream-lifecycle-$mode.exe" "$mode.obj" support.obj \
        msvcp.lib kernel32.lib ucrtbase.lib
done

# Cross-DLL package: construction in the producer, writing and deletion in the
# consumer. Each DLL binds its own msvcp140.dll imports.
compile -c "$here/producer.cpp" -o producer.obj
compile -c "$here/consumer.cpp" -o consumer.obj
compile -c "$here/entry.cpp" -o entry.obj
link /dll /noentry /nodefaultlib /timestamp:0 /machine:x64 "/def:producer.def" \
    "/out:$outdir/xenora_ostream_producer.dll" /implib:producer_impl.lib \
    producer.obj support.obj msvcp.lib kernel32.lib ucrtbase.lib
link /dll /noentry /nodefaultlib /timestamp:0 /machine:x64 "/def:consumer.def" \
    "/out:$outdir/xenora_ostream_consumer.dll" /implib:consumer_impl.lib \
    consumer.obj support.obj msvcp.lib kernel32.lib ucrtbase.lib
link /entry:entry /subsystem:console /nodefaultlib /timestamp:0 /machine:x64 \
    "/out:$outdir/basic-ostream-lifecycle-package.exe" entry.obj support.obj \
    producer_impl.lib consumer_impl.lib msvcp.lib kernel32.lib ucrtbase.lib
