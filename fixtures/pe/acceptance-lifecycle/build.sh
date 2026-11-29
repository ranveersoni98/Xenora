#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Build the original V4 application, its engine DLL, a variant that imports an
# unsupported graphics call and one that reads its input with ReadFile. `--check` compares every image.
set -eu

case $# in
    0) check=false ;;
    1) [ "$1" = --check ] || { echo "usage: $0 [--check]" >&2; exit 2; }; check=true ;;
    *) echo "usage: $0 [--check]" >&2; exit 2 ;;
esac

here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
native_check=$here/../../../scripts/check-native-tool.sh
clang=${CLANG:-/opt/homebrew/opt/llvm/bin/clang}
linker=${LLD_LINK:-/opt/homebrew/bin/lld-link}
if [ -z "${CLANG:-}" ] && [ ! -x "$clang" ]; then
    clang=$(command -v clang)
fi
for tool in "$clang" "$linker"; do
    sh "$native_check" "$tool"
done

scratch=$(mktemp -d "${TMPDIR:-/tmp}/xenora-acceptance-lifecycle.XXXXXX")
trap 'rm -rf "$scratch"' EXIT
cd "$scratch"

compile() {
    arch -arm64 "$clang" --target=x86_64-pc-windows-msvc -std=c17 -O1 -Wall -Wextra -Werror \
        -ffreestanding -fno-builtin -fno-stack-protector -fno-vectorize -fno-slp-vectorize \
        -mno-stack-arg-probe "$@"
}
compile -c "$here/app.c" -o app.obj
compile -DUNSUPPORTED -c "$here/app.c" -o app_unsupported.obj
compile -DREADFILE_INPUT -c "$here/app.c" -o app_readfile.obj
compile -c "$here/engine.c" -o engine.obj

names=$(sed -n 's/^IMPORT .*[ *]\([A-Za-z][A-Za-z0-9]*\)(.*/\1/p' "$here/app.c" "$here/engine.c" \
    | sort -u | grep -v '^EngineLog$')
library() {
    { echo "LIBRARY $1"; echo EXPORTS; sed 's/^/    /'; } > "$2.def"
    arch -arm64 "$linker" /lib /machine:x64 /def:"$2.def" /out:"$2.lib"
}
echo "$names" | grep '^X[GT]' | library xgameruntime.dll xgame
echo "$names" | grep '^Xenora' | library xenora_graphics.dll graphics
echo "$names" | grep -v '^X' | library kernel32.dll kernel32
echo EngineLog | library engine.dll engine

link() { arch -arm64 "$linker" /nodefaultlib /timestamp:0 /machine:x64 "$@"; }
link /dll /entry:DllMain /out:engine.dll engine.obj kernel32.lib
for variant in app app_unsupported app_readfile; do
    link /entry:entry /subsystem:console /out:"$variant.exe" "$variant.obj" \
        engine.lib kernel32.lib xgame.lib graphics.lib
done

for image in app.exe app_unsupported.exe app_readfile.exe engine.dll; do
    if "$check"; then
        cmp "$image" "$here/$image"
    else
        install -m 0644 "$image" "$here/$image"
    fi
done
