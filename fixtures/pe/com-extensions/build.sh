#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
set -eu
here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
out=${1:?usage: build.sh OUTPUT_DIRECTORY}
mkdir -p "$out"
out=$(cd -- "$out" && pwd)
clang=${CLANG:-$(xcrun --find clang)}
linker=$(sh "$here/../../../scripts/find-win64-linker.sh")

test "$(uname -m)" = arm64
for tool in "$clang" "$linker"; do
    file -L "$tool"
    lipo -archs "$tool"
    lipo "$tool" -verify_arch arm64
    otool -L "$tool"
done

link() {
    case "${linker##*/}" in
        rust-lld) arch -arm64 "$linker" -flavor link "$@" ;;
        *) arch -arm64 "$linker" "$@" ;;
    esac
}
scratch=$(mktemp -d "${TMPDIR:-/tmp}/xenora-com-extensions.XXXXXX")
trap 'rm -rf "$scratch"' EXIT
cd "$scratch"
cat > kernel32.def <<'DEF'
LIBRARY kernel32.dll
EXPORTS
    ExitProcess
    CloseHandle
    CreateThread
    GetExitCodeThread
    WaitForSingleObject
DEF
cat > ole32.def <<'DEF'
LIBRARY ole32.dll
EXPORTS
    CoCreateInstance
    CoCreateInstanceEx
    CoGetClassObject
    CoInitializeEx
    CoUninitialize
    CoTaskMemFree
DEF
cat > fixture.def <<'DEF'
LIBRARY xenora_com_fixture.dll
EXPORTS
    DllCanUnloadNow
DEF
cat > combase.def <<'DEF'
LIBRARY xenora_winrt_fixture.dll
EXPORTS
    RoInitialize
    RoUninitialize
    RoGetActivationFactory
    RoActivateInstance
    WindowsCreateString
    WindowsDuplicateString
    WindowsDeleteString
    WindowsGetStringRawBuffer
    WindowsGetStringLen
    WindowsIsStringEmpty
    WindowsCompareStringOrdinal
DEF
cat > oleaut32.def <<'DEF'
LIBRARY xenora_automation_fixture.dll
EXPORTS
    SysAllocStringLen
    SysStringLen
    SysStringByteLen
    SysFreeString
    VariantInit
    VariantClear
    VariantCopy
    VariantChangeType
    SafeArrayCreateVector
    SafeArrayGetDim
    SafeArrayGetLBound
    SafeArrayGetUBound
    SafeArrayPutElement
    SafeArrayGetElement
    SafeArrayAccessData
    SafeArrayUnaccessData
    SafeArrayDestroy
DEF
for library in kernel32 ole32 fixture combase oleaut32; do
    link /lib /machine:x64 "/def:$library.def" "/out:$library.lib"
done
build() {
    source=$1
    name=$2
    shift 2
    arch -arm64 "$clang" --target=x86_64-pc-windows-msvc -std=c++20 -O1 -Wall -Wextra -Werror \
        -ffreestanding -fno-builtin -fno-exceptions -fno-rtti -fno-stack-protector \
        -fno-vectorize -fno-slp-vectorize "$@" -c "$here/$source.cpp" -o guest.obj
    link /entry:entry /subsystem:console /nodefaultlib /timestamp:0 /machine:x64 \
        "/out:$out/$name.exe" guest.obj kernel32.lib ole32.lib fixture.lib combase.lib oleaut32.lib
}
build com com
build com stale -DTEST_STALE
build winrt winrt
build automation automation
