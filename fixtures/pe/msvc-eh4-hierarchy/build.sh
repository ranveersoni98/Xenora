#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Build and inspect an original Microsoft x64 C++20 FrameHandler4 witness.
#
# CLANG_FH4 must identify a native ARM64 compiler with real -fms-cxx-eh4
# support. The public experimental producer investigated for this witness is
# maj113/llvm-pe, commit 78d2467473a6bc64041cf6e9674ebc3a1f42c703:
# https://github.com/maj113/llvm-pe/pull/1
# The successful local native source build reports clang version 24.0.0git.
# LLVM/Clang source is Apache-2.0 WITH LLVM-exception. Build the compiler outside
# Xenora; no compiler code or proprietary SDK is distributed with this fixture.
# A source-only CMake build can enable projects=clang and targets=X86 with
# CMAKE_OSX_ARCHITECTURES=arm64; the resulting clang host must be ARM64.
#
# Usage: CLANG_FH4=/absolute/path/to/clang sh build.sh OUTPUT_DIRECTORY
# Optional HOST_CLANG, LLVM_READOBJ and PYTHON3 override the native host tools.
# Outputs include the source-built guest PE images, compiler objects,
# independent native host-language control, and raw metadata reports.
# A compiler that emits EH3 or fails to emit FH4 is explicitly refused.
set -eu
here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
out=${1:?usage: build.sh OUTPUT_DIRECTORY}
mkdir -p "$out"
out=$(cd -- "$out" && pwd)
clang=${CLANG_FH4:?set CLANG_FH4 to a native compiler with FH4 support}
host=${HOST_CLANG:-$(xcrun --find clang++)}
linker=$(sh "$here/../../../scripts/find-win64-linker.sh")
python=${PYTHON3:-$(command -v python3)}
readobj=${LLVM_READOBJ:-}
if [ -z "$readobj" ]; then
    readobj=$(command -v llvm-readobj 2>/dev/null || true)
fi
if [ -z "$readobj" ]; then
    readobj=/opt/homebrew/opt/llvm/bin/llvm-readobj
fi

check_native() {
    test -x "$1"
    file -L "$1"
    lipo -archs "$1"
    lipo "$1" -verify_arch arm64 || lipo "$1" -verify_arch arm64e
    otool -L "$1"
}

test "$(uname -m)" = arm64
for tool in "$clang" "$host" "$linker" "$readobj" "$python"; do
    check_native "$tool"
done
"$clang" --version > "$out/fh4-compiler.txt"
cat "$out/fh4-compiler.txt"

link() {
    case "${linker##*/}" in
        rust-lld) "$linker" -flavor link "$@" ;;
        *) "$linker" "$@" ;;
    esac
}

compile() {
    "$clang" --target=x86_64-pc-windows-msvc -std=c++20 -O1 -Wall -Wextra -Werror \
        -ffreestanding -fno-builtin -fno-stack-protector -frtti \
        -fexceptions -fcxx-exceptions -fms-cxx-eh4 -c "$here/witness.cpp" "$@"
}

scratch=$(mktemp -d "${TMPDIR:-/tmp}/xenora-msvc-eh4.XXXXXX")
trap 'rm -rf "$scratch"' EXIT
cd "$scratch"

# Independently run the same language-level normal and exception paths as a
# native ARM64 program. This checks the authored trace expectations using the
# host C++ ABI; it says nothing about the guest ABI or Xenora execution.
# Its secondary-base layout and type_info identity checks are ABI-specific.
"$host" -std=c++20 -O1 -Wall -Wextra -Werror "$here/witness.cpp" -o "$out/host-reference"
check_native "$out/host-reference"
"$out/host-reference"
printf '%s\n' 'Native C++ language-level reference: passed'

cat > kernel32.def <<'DEF'
LIBRARY kernel32.dll
EXPORTS
    ExitProcess
DEF
cat > vcruntime140.def <<'DEF'
LIBRARY vcruntime140.dll
EXPORTS
    _CxxThrowException
    __RTDynamicCast
    __RTtypeid
    __RTCastToVoid
DEF
cat > vcruntime140_1.def <<'DEF'
LIBRARY vcruntime140_1.dll
EXPORTS
    __CxxFrameHandler4
DEF
for library in kernel32 vcruntime140 vcruntime140_1; do
    link /lib /machine:x64 "/def:$library.def" "/out:$library.lib"
done

# The inert type_info vftable symbol comes from the existing original EH3
# fixture. Our witness compares type_info addresses and never invokes its
# members. All exception and RTTI runtime entry points remain genuine imports.
"$clang" --target=x86_64-pc-windows-msvc -c \
    "$here/../msvc-eh3-scalar/inert_type_info_vtable.s" -o type-info.obj
compile -o "$out/hierarchy.obj"
compile -DNORMAL_WITNESS -o "$out/control.obj"

inspect() {
    name=$1
    "$readobj" --sections --relocations --unwind "$out/$name.obj" > "$out/$name-object.txt"
    grep -Fq '.xdata' "$out/$name-object.txt"
    grep -Fq '.pdata' "$out/$name-object.txt"
    if [ "$name" = hierarchy ]; then
        grep -Fq '__CxxFrameHandler4' "$out/$name-object.txt"
    fi
    if grep -Fq '__CxxFrameHandler3' "$out/$name-object.txt"; then
        printf '%s\n' "Unexpected EH3 metadata in $name.obj" >&2
        exit 1
    fi

    link /entry:entry /subsystem:console /nodefaultlib /timestamp:0 /machine:x64 \
        "/out:$out/$name.exe" "$out/$name.obj" type-info.obj \
        kernel32.lib vcruntime140.lib vcruntime140_1.lib
    "$readobj" --file-headers --sections --coff-imports --unwind "$out/$name.exe" > "$out/$name-pe.txt"
    grep -Fq 'IMAGE_FILE_MACHINE_AMD64' "$out/$name-pe.txt"
    grep -Fq 'Magic: 0x20B' "$out/$name-pe.txt"
    grep -Fq '.pdata' "$out/$name-pe.txt"
    grep -Fq 'Symbol: ExitProcess' "$out/$name-pe.txt"
    if [ "$name" = hierarchy ]; then
        grep -Fq 'vcruntime140_1.dll' "$out/$name-pe.txt"
        for symbol in __CxxFrameHandler4 _CxxThrowException __RTDynamicCast __RTtypeid; do
            grep -Fq "Symbol: $symbol " "$out/$name-pe.txt"
        done
    fi
    if grep -Fq '__CxxFrameHandler3' "$out/$name-pe.txt"; then
        printf '%s\n' "Unexpected EH3 import in $name.exe" >&2
        exit 1
    fi
}

inspect hierarchy
inspect control
"$python" "$here/inspect_fh4.py" "$out/hierarchy.exe" > "$out/hierarchy-fh4-metadata.txt"
cat "$out/hierarchy-fh4-metadata.txt"
if "$python" "$here/inspect_fh4.py" "$out/control.exe" > "$out/control-fh4-refusal.txt" 2>&1; then
    printf '%s\n' 'The normal control unexpectedly satisfied the EH4 hierarchy verifier' >&2
    exit 1
fi
printf '%s\n' "FH4 metadata and import witnesses written to $out; guest PE execution is a separate check."
