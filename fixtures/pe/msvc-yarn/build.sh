#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
set -eu
here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
clang=${CLANG:-/opt/homebrew/opt/llvm/bin/clang}
linker=${LLD_LINK:-}
if [ -z "$linker" ]; then
    linker=/opt/homebrew/opt/lld/bin/lld-link
    if [ ! -x "$linker" ]; then
        host=$(rustc -vV | sed -n 's/^host: //p')
        linker="$(rustc --print sysroot)/lib/rustlib/$host/bin/rust-lld"
    fi
fi
for tool in "$clang" "$linker"; do
    [ -x "$tool" ] && lipo "$tool" -verify_arch arm64 >/dev/null 2>&1 || { echo "Native ARM64 tool required: $tool" >&2; exit 1; }
done
flavor=
if [ "$(basename "$linker")" = rust-lld ]; then
    flavor="-flavor link"
fi
# $flavor is empty or two words on purpose.
# shellcheck disable=SC2086
link() { "$linker" $flavor "$@"; }
scratch=$(mktemp -d "${TMPDIR:-/tmp}/xenora-yarn.XXXXXX")
trap 'rm -rf "$scratch"' EXIT
cd "$scratch"
cat > msvcp.def <<'EOF'
LIBRARY msvcp140.dll
EXPORTS
 ??0?$_Yarn@D@std@@QEAA@XZ
 ??0?$_Yarn@D@std@@QEAA@PEBD@Z
 ??0?$_Yarn@D@std@@QEAA@AEBV01@@Z
 ??1?$_Yarn@D@std@@QEAA@XZ
 ??4?$_Yarn@D@std@@QEAAAEAV01@AEBV01@@Z
 ??4?$_Yarn@D@std@@QEAAAEAV01@PEBD@Z
 ?empty@?$_Yarn@D@std@@QEBA_NXZ
 ?c_str@?$_Yarn@D@std@@QEBAPEBDXZ
 ?_Empty@?$_Yarn@D@std@@QEBA_NXZ
 ?_C_str@?$_Yarn@D@std@@QEBAPEBDXZ
 ?_Tidy@?$_Yarn@D@std@@AEAAXXZ
 ??0?$_Yarn@_W@std@@QEAA@XZ
 ??0?$_Yarn@_W@std@@QEAA@PEB_W@Z
 ??0?$_Yarn@_W@std@@QEAA@AEBV01@@Z
 ??1?$_Yarn@_W@std@@QEAA@XZ
 ??4?$_Yarn@_W@std@@QEAAAEAV01@AEBV01@@Z
 ??4?$_Yarn@_W@std@@QEAAAEAV01@PEB_W@Z
 ?empty@?$_Yarn@_W@std@@QEBA_NXZ
 ?c_str@?$_Yarn@_W@std@@QEBAPEB_WXZ
 ?_Empty@?$_Yarn@_W@std@@QEBA_NXZ
 ?_C_str@?$_Yarn@_W@std@@QEBAPEB_WXZ
 ?_Tidy@?$_Yarn@_W@std@@AEAAXXZ
 ??0?$_Yarn@G@std@@QEAA@XZ
 ??0?$_Yarn@G@std@@QEAA@PEBG@Z
 ??0?$_Yarn@G@std@@QEAA@AEBV01@@Z
 ??1?$_Yarn@G@std@@QEAA@XZ
 ??4?$_Yarn@G@std@@QEAAAEAV01@AEBV01@@Z
 ??4?$_Yarn@G@std@@QEAAAEAV01@PEBG@Z
 ?empty@?$_Yarn@G@std@@QEBA_NXZ
 ?c_str@?$_Yarn@G@std@@QEBAPEBGXZ
 ?_Empty@?$_Yarn@G@std@@QEBA_NXZ
 ?_C_str@?$_Yarn@G@std@@QEBAPEBGXZ
 ?_Tidy@?$_Yarn@G@std@@AEAAXXZ
EOF
printf 'LIBRARY kernel32.dll\nEXPORTS\n ExitProcess\n' > kernel.def
for lib in msvcp kernel; do
    link /lib /def:"$lib.def" /machine:x64 /out:"$lib.lib"
done
for mode in normal badfree; do
    define=
    [ "$mode" = normal ] || define="-DXENORA_BAD_FREE"
    "$clang" --target=x86_64-pc-windows-msvc -x c++ -std=c++20 -O1 -Wall -Wextra -Werror -ffreestanding -fno-builtin -fno-exceptions -fno-rtti -fno-stack-protector $define -c "$here/guest.cpp" -o guest.obj
    link /entry:entry /subsystem:console /nodefaultlib /timestamp:0 /machine:x64 /out:guest.exe guest.obj msvcp.lib kernel.lib
    destination="$here/msvc-yarn.exe"
    [ "$mode" = normal ] || destination="$here/msvc-yarn-badfree.exe"
    if [ "${1:-}" = --check ]; then cmp guest.exe "$destination"; else install -m 0644 guest.exe "$destination"; fi
done
