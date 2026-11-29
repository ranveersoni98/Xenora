#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Usage: fixtures/pe/msvc-input-character/build.sh OUTPUT_DIRECTORY
# Original guests for the bounded Microsoft x64 output-character path.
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
    lipo "$tool" -verify_arch arm64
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

scratch=$(mktemp -d "${TMPDIR:-/tmp}/xenora-input-character.XXXXXX")
trap 'rm -rf "$scratch"' EXIT
cd "$scratch"

# Every runtime export a compiled caller may reach. The plain virtual base
# implementations resolve through the same import library: the derived vtable
# references them exactly as a compiled caller does.
cat > msvcp.def <<'DEF'
LIBRARY msvcp140.dll
EXPORTS
    ??0?$basic_streambuf@DU?$char_traits@D@std@@@std@@IEAA@XZ
    ??1?$basic_streambuf@DU?$char_traits@D@std@@@std@@UEAA@XZ
    ??0?$basic_istream@DU?$char_traits@D@std@@@std@@QEAA@PEAV?$basic_streambuf@DU?$char_traits@D@std@@@1@_N@Z
    ??1?$basic_istream@DU?$char_traits@D@std@@@std@@UEAA@XZ
    ??1?$basic_ios@DU?$char_traits@D@std@@@std@@UEAA@XZ
    ??_D?$basic_istream@DU?$char_traits@D@std@@@std@@QEAAXXZ
    ?sgetc@?$basic_streambuf@DU?$char_traits@D@std@@@std@@QEAAHXZ
    ?sbumpc@?$basic_streambuf@DU?$char_traits@D@std@@@std@@QEAAHXZ
    ?peek@?$basic_istream@DU?$char_traits@D@std@@@std@@QEAAHXZ
    ?get@?$basic_istream@DU?$char_traits@D@std@@@std@@QEAAHXZ
    ?get@?$basic_istream@DU?$char_traits@D@std@@@std@@QEAAAEAV12@AEAD@Z
    ?_Lock@?$basic_streambuf@DU?$char_traits@D@std@@@std@@UEAAXXZ
    ?_Unlock@?$basic_streambuf@DU?$char_traits@D@std@@@std@@UEAAXXZ
    ?overflow@?$basic_streambuf@DU?$char_traits@D@std@@@std@@MEAAHH@Z
    ?pbackfail@?$basic_streambuf@DU?$char_traits@D@std@@@std@@MEAAHH@Z
    ?showmanyc@?$basic_streambuf@DU?$char_traits@D@std@@@std@@MEAA_JXZ
    ?underflow@?$basic_streambuf@DU?$char_traits@D@std@@@std@@MEAAHXZ
    ?uflow@?$basic_streambuf@DU?$char_traits@D@std@@@std@@MEAAHXZ
    ?xsgetn@?$basic_streambuf@DU?$char_traits@D@std@@@std@@MEAA_JPEAD_J@Z
    ?xsputn@?$basic_streambuf@DU?$char_traits@D@std@@@std@@MEAA_JPEBD_J@Z
    ?seekoff@?$basic_streambuf@DU?$char_traits@D@std@@@std@@MEAAPEAX_JII@Z
    ?seekpos@?$basic_streambuf@DU?$char_traits@D@std@@@std@@MEAAPEAXPEAXI@Z
    ?setbuf@?$basic_streambuf@DU?$char_traits@D@std@@@std@@MEAAPEAV12@PEAD_J@Z
    ?sync@?$basic_streambuf@DU?$char_traits@D@std@@@std@@MEAAHXZ
    ?imbue@?$basic_streambuf@DU?$char_traits@D@std@@@std@@MEAAXAEBVlocale@2@@Z
DEF
cat > kernel32.def <<'DEF'
LIBRARY kernel32.dll
EXPORTS
    ExitProcess
DEF
for module in msvcp kernel32; do
    link /lib "/def:$module.def" /machine:x64 "/out:$module.lib"
done

compile -c "$here/guest.cpp" -o guest.obj
link /entry:entry /subsystem:console /nodefaultlib /timestamp:0 /machine:x64 \
    "/out:$outdir/msvc-input-character.exe" \
    guest.obj msvcp.lib kernel32.lib
