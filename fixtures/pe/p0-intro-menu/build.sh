#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
set -eu
case $# in
    0) check=false ;;
    1) [ "$1" = --check ] || exit 2; check=true ;;
    *) exit 2 ;;
esac
here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
clang=${CLANG:-/opt/homebrew/opt/llvm/bin/clang}
linker=${LLD_LINK:-/opt/homebrew/bin/lld-link}
for tool in "$clang" "$linker"; do
    sh "$here/../../../scripts/check-native-tool.sh" "$tool"
done
scratch=$(mktemp -d "${TMPDIR:-/tmp}/xenora-p0-intro-menu.XXXXXX")
trap 'rm -rf "$scratch"' EXIT
arch -arm64 "$clang" --target=x86_64-pc-windows-msvc -std=c17 -O1 -Wall -Wextra -Werror \
    -ffreestanding -fno-builtin -fno-stack-protector -fno-vectorize -fno-slp-vectorize \
    -mno-stack-arg-probe -c "$here/intro-menu.c" -o "$scratch/intro-menu.obj"
cd "$scratch"
library() {
    { echo "LIBRARY $1"; echo EXPORTS; sed 's/^/    /'; } > "$2.def"
    arch -arm64 "$linker" /lib /machine:x64 /def:"$2.def" /out:"$2.lib"
}
names=$(sed -n 's/^IMPORT .*[ *]\([A-Za-z][A-Za-z0-9]*\)(.*/\1/p' "$here/intro-menu.c")
echo "$names" | grep '^Xenora' | library xenora_graphics.dll graphics
echo "$names" | grep -v '^Xenora' | library kernel32.dll kernel32
printf 'XenoraSessionNextInput\nXenoraSessionPresent\nXenoraSessionFinish\n' \
    | library xenora-session-v1.dll session
arch -arm64 "$linker" /entry:entry /subsystem:console /nodefaultlib /timestamp:0 /machine:x64 \
    /out:intro-menu.exe intro-menu.obj graphics.lib kernel32.lib session.lib
if "$check"; then
    cmp intro-menu.exe "$here/intro-menu.exe"
else
    install -m 0644 intro-menu.exe "$here/intro-menu.exe"
fi
