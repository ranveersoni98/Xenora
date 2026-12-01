#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
set -eu
here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
clang=${CLANG:-$(xcrun --find clang)}
linker=$(sh "$here/../../../../scripts/find-win64-linker.sh")
rc=${LLVM_RC:-$(command -v llvm-rc || true)}
if [ -z "$rc" ] && [ -x /opt/homebrew/opt/llvm/bin/llvm-rc ]; then
    rc=/opt/homebrew/opt/llvm/bin/llvm-rc
fi
for tool in "$clang" "$linker" "$rc"; do
    [ -x "$tool" ] || { echo "Missing native fixture tool: $tool" >&2; exit 1; }
    lipo "$tool" -verify_arch arm64
    file "$tool"
    lipo -archs "$tool"
    otool -L "$tool"
done
link() {
    case "${linker##*/}" in
        rust-lld) arch -arm64 "$linker" -flavor link "$@" ;;
        *) arch -arm64 "$linker" "$@" ;;
    esac
}
case "${1:-}" in
    "") check=0 ;;
    --check) check=1 ;;
    *) echo 'usage: build.sh [--check]' >&2; exit 2 ;;
esac
tmp=$(mktemp -d "${TMPDIR:-/tmp}/xenora-resource-api.XXXXXX")
trap 'rm -rf "$tmp"' EXIT
cd "$tmp"
cat > kernel32.def <<'DEF'
LIBRARY kernel32.dll
EXPORTS
    ExitProcess
    FindResourceA
    FindResourceW
    FindResourceExW
    LoadResource
    LockResource
    SizeofResource
    EnumResourceLanguagesW
    CreateActCtxW
    ActivateActCtx
    DeactivateActCtx
    GetCurrentActCtx
    ReleaseActCtx
DEF
cat > user32.def <<'DEF'
LIBRARY user32.dll
EXPORTS
    LoadStringW
DEF
cat > version.def <<'DEF'
LIBRARY version.dll
EXPORTS
    GetFileVersionInfoSizeW
    GetFileVersionInfoW
    VerQueryValueW
DEF
for module in kernel32 user32 version; do
    link /lib "/def:$module.def" /machine:x64 "/out:$module.lib"
done
printf 'SELF\000English\377' > english.bin
printf 'SELF\000French\376' > french.bin
printf 'DLL\000English\377' > dll-english.bin
printf 'DLL\000French\376' > dll-french.bin
cp "$here/resource-api.rc" "$here/provider.rc" "$here/provider.manifest" .
arch -arm64 "$rc" /fo resource-api.res resource-api.rc
arch -arm64 "$rc" /fo provider.res provider.rc
compile() {
    arch -arm64 "$clang" --target=x86_64-pc-windows-msvc -O1 -Wall -Wextra -Werror \
        -ffreestanding -fno-builtin -fno-stack-protector -fno-vectorize -fno-slp-vectorize "$@"
}
compile -c "$here/resource-api.c" -o resource-api.obj
compile -c "$here/provider.c" -o provider.obj
link /dll /noentry /nodefaultlib /timestamp:0 /machine:x64 \
    /base:0x150100000 /out:resource-api.dll /implib:resource-api.lib provider.obj provider.res
link /entry:entry /subsystem:console /nodefaultlib /timestamp:0 /machine:x64 \
    /base:0x150000000 /out:resource-api.exe resource-api.obj resource-api.res kernel32.lib user32.lib version.lib resource-api.lib
for output in resource-api.exe resource-api.dll; do
    if [ "$check" = 1 ]; then
        cmp "$output" "$here/$output"
    else
        cp "$output" "$here/$output"
        chmod 644 "$here/$output"
    fi
    file "$here/$output"
done
