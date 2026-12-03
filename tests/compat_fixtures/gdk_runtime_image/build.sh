#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
set -eu
here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
root=$(CDPATH= cd -- "$here/../../.." && pwd)
out=${1:?usage: build.sh OUTPUT_DIRECTORY}
mkdir -p "$out"
out=$(CDPATH= cd -- "$out" && pwd)
clang=${CLANG:-$(xcrun --find clang)}
linker=$(sh "$root/scripts/find-win64-linker.sh")
for tool in "$clang" "$linker"; do
    file -bL "$tool" | grep -q arm64
    lipo "$tool" -verify_arch arm64
    otool -L "$tool" >/dev/null
done
tmp=$(mktemp -d "${TMPDIR:-/tmp}/xenora-gdk-image.XXXXXX")
trap 'rm -rf "$tmp"' EXIT
cd "$tmp"
cat > kernel32.def <<'DEF'
LIBRARY kernel32.dll
EXPORTS
    LoadLibraryExW
    GetProcAddress
    GetLastError
    FreeLibrary
DEF
cat > runtime.def <<'DEF'
LIBRARY xgameruntime.dll
EXPORTS
    XGameRuntimeInitialize
    XGameRuntimeInitializeWithOptions
    XGameRuntimeUninitialize
    XSystemGetRuntimeInfo
    XenoraFixtureInitialized
DEF
cat > wrong.def <<'DEF'
LIBRARY wrong.dll
EXPORTS
    XGameRuntimeInitialize
DEF
cat > missing.def <<'DEF'
LIBRARY xgameruntime.dll
EXPORTS
    XGameRuntimeInitialize
    XGameRuntimeInitializeWithOptions
    XGameRuntimeUninitialize
    XenoraFixtureInitialized
DEF
"$linker" /lib /machine:x64 /def:kernel32.def /out:kernel32.lib
"$linker" /lib /machine:x64 /def:runtime.def /out:runtime.lib
"$clang" --target=x86_64-pc-windows-msvc -O1 -Wall -Wextra -Werror -ffreestanding -fno-builtin -fno-stack-protector -c "$here/provider.c" -o provider.obj
"$linker" /dll /entry:DllMain /nodefaultlib /machine:x64 /timestamp:0 /def:runtime.def \
    "/out:$out/xgameruntime.dll" provider.obj
"$linker" /dll /entry:DllMain /nodefaultlib /machine:x64 /timestamp:0 /def:wrong.def \
    "/out:$out/wrong.dll" provider.obj
mkdir -p "$out/missing"
"$linker" /dll /entry:DllMain /nodefaultlib /machine:x64 /timestamp:0 /def:missing.def \
    "/out:$out/missing/xgameruntime.dll" provider.obj
"$clang" --target=x86_64-pc-windows-msvc -O1 -Wall -Wextra -Werror -ffreestanding -fno-builtin -fno-stack-protector -c "$here/dynamic.c" -o dynamic.obj
"$linker" /entry:entry /subsystem:console /nodefaultlib /machine:x64 /timestamp:0 \
    "/out:$out/gdk-dynamic.exe" dynamic.obj kernel32.lib
"$clang" --target=x86_64-pc-windows-msvc -O1 -Wall -Wextra -Werror -ffreestanding -fno-builtin -fno-stack-protector -c "$here/synthetic.c" -o synthetic.obj
"$linker" /entry:entry /subsystem:console /nodefaultlib /machine:x64 /timestamp:0 \
    "/out:$out/gdk-synthetic.exe" synthetic.obj kernel32.lib
"$clang" --target=x86_64-pc-windows-msvc -O1 -Wall -Wextra -Werror -ffreestanding -fno-builtin -fno-stack-protector -c "$here/static.c" -o static.obj
"$linker" /entry:entry /subsystem:console /nodefaultlib /machine:x64 /timestamp:0 \
    "/out:$out/gdk-static.exe" static.obj kernel32.lib runtime.lib
