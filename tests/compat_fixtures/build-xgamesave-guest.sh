#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
set -eu
here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
out=${1:-"$here/../../artifacts/xgamesave-guest"}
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
link() { case "${linker##*/}" in rust-lld) "$linker" -flavor link "$@" ;; *) "$linker" "$@" ;; esac; }
temp=$(mktemp -d "${TMPDIR:-/tmp}/xenora-xgamesave.XXXXXX")
trap 'rm -rf "$temp"' EXIT
cd "$temp"
cat > xgameruntime.def <<'DEF'
LIBRARY xgameruntime.dll
EXPORTS
    XGameRuntimeInitialize
    XGameRuntimeUninitialize
    XTaskQueueCreate
    XTaskQueueCloseHandle
    XUserAddAsync
    XUserAddResult
    XUserGetId
    XUserGetLocalId
    XUserGetGamertag
    XUserDuplicateHandle
    XUserCloseHandle
    XGameSaveInitializeProvider
    XGameSaveInitializeProviderAsync
    XGameSaveInitializeProviderResult
    XGameSaveCloseProvider
    XGameSaveCreateContainer
    XGameSaveCloseContainer
    XGameSaveCreateUpdate
    XGameSaveCloseUpdate
    XGameSaveSubmitBlobWrite
    XGameSaveSubmitBlobDelete
    XGameSaveSubmitUpdate
    XGameSaveSubmitUpdateAsync
    XGameSaveSubmitUpdateResult
    XGameSaveGetRemainingQuota
    XGameSaveGetRemainingQuotaAsync
    XGameSaveGetRemainingQuotaResult
    XGameSaveEnumerateContainerInfo
    XGameSaveEnumerateContainerInfoByName
    XGameSaveGetContainerInfo
    XGameSaveEnumerateBlobInfo
    XGameSaveEnumerateBlobInfoByName
    XGameSaveReadBlobData
    XGameSaveReadBlobDataAsync
    XGameSaveReadBlobDataResult
    XGameSaveDeleteContainer
    XGameSaveDeleteContainerAsync
    XGameSaveDeleteContainerResult
DEF
cat > kernel32.def <<'DEF'
LIBRARY kernel32.dll
EXPORTS
    ExitProcess
    GetEnvironmentVariableA
    GetStdHandle
    WriteConsoleA
DEF
case "${2:-}" in
  "")
    check_handles=1
    cat > xenora-save-test.def <<'DEF'
LIBRARY xenora-save-test.dll
EXPORTS
    OpenHandleCount
DEF
    link /lib /def:xenora-save-test.def /machine:x64 /out:xenora-save-test.lib
    set -- xenora-save-test.lib
    ;;
  --ordinary)
    check_handles=0
    set --
    ;;
  *)
    echo "Expected --ordinary or no fixture mode" >&2
    exit 2
    ;;
esac
link /lib /def:xgameruntime.def /machine:x64 /out:xgameruntime.lib
link /lib /def:kernel32.def /machine:x64 /out:kernel32.lib
"$clang" --target=x86_64-pc-windows-msvc -O1 -Wall -Wextra -Werror \
  -ffreestanding -fno-builtin -fno-stack-protector -fno-vectorize -fno-slp-vectorize \
  -DXENORA_SAVE_HANDLE_WITNESS="$check_handles" -c "$here/xgamesave_guest.c" -o guest.obj
link /entry:write_entry /subsystem:console /nodefaultlib /timestamp:0 /machine:x64 \
  /out:"$out/xgamesave-write.exe" guest.obj xgameruntime.lib kernel32.lib "$@"
link /entry:read_entry /subsystem:console /nodefaultlib /timestamp:0 /machine:x64 \
  /out:"$out/xgamesave-read.exe" guest.obj xgameruntime.lib kernel32.lib "$@"
link /entry:async_entry /subsystem:console /nodefaultlib /timestamp:0 /machine:x64 \
  /out:"$out/xgamesave-async.exe" guest.obj xgameruntime.lib kernel32.lib "$@"

if [ "$check_handles" = 0 ]; then
    link /entry:reject_async_entry /subsystem:console /nodefaultlib /timestamp:0 /machine:x64 \
      /out:"$out/xgamesave-reject-async.exe" guest.obj xgameruntime.lib kernel32.lib
    link /entry:profile_entry /subsystem:console /nodefaultlib /timestamp:0 /machine:x64 \
      /out:"$out/xgamesave-profile.exe" guest.obj xgameruntime.lib kernel32.lib
    link /entry:missing_entry /subsystem:console /nodefaultlib /timestamp:0 /machine:x64 \
      /out:"$out/xgamesave-missing.exe" guest.obj xgameruntime.lib kernel32.lib
fi
