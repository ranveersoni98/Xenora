#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
set -eu
here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
out=${1:-"$here/../../artifacts/crypt32-guest"}
mkdir -p "$out"
out=$(CDPATH= cd -- "$out" && pwd)

clang=${CLANG:-$(xcrun --find clang)}
linker=$(sh "$here/../../scripts/find-win64-linker.sh")
for tool in "$clang" "$linker"; do
    case "$(file -bL "$tool")" in
        *arm64*) ;;
        *) echo "Expected a native ARM64 tool: $tool" >&2; exit 1 ;;
    esac
    lipo "$tool" -verify_arch arm64
done

link() {
    case "${linker##*/}" in
        rust-lld) "$linker" -flavor link "$@" ;;
        *) "$linker" "$@" ;;
    esac
}

temp=$(mktemp -d "${TMPDIR:-/tmp}/xenora-crypt32.XXXXXX")
trap 'rm -rf "$temp"' EXIT
cd "$temp"
cat > crypt32.def <<'DEF'
LIBRARY crypt32.dll
EXPORTS
    CryptBinaryToStringA
    CryptBinaryToStringW
    CryptStringToBinaryA
    CryptStringToBinaryW
    CryptProtectData
    CryptUnprotectData
    CryptProtectMemory
    CryptUnprotectMemory
    CertOpenStore
    CertCloseStore
    CertAddEncodedCertificateToStore
    CertEnumCertificatesInStore
    CertFindCertificateInStore
    CertDuplicateCertificateContext
    CertFreeCertificateContext
DEF
cat > kernel32.def <<'DEF'
LIBRARY kernel32.dll
EXPORTS
    ExitProcess
    GetLastError
    LocalFree
DEF
link /lib /def:crypt32.def /machine:x64 /out:crypt32.lib
link /lib /def:kernel32.def /machine:x64 /out:kernel32.lib
"$clang" --target=x86_64-pc-windows-msvc -O1 -Wall -Wextra \
    -ffreestanding -fno-builtin -fno-stack-protector \
    -c "$here/crypt32_guest.c" -o guest.obj
link /entry:entry /subsystem:console /nodefaultlib /timestamp:0 /machine:x64 \
    "/out:$out/crypt32-guest.exe" guest.obj crypt32.lib kernel32.lib
