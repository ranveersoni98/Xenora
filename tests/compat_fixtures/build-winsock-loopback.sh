#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
set -eu

here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
out=$1
mkdir -p "$out"
out=$(CDPATH= cd -- "$out" && pwd)
clang=${CLANG:-$(xcrun --find clang)}
linker=$(sh "$here/../../scripts/find-win64-linker.sh")
for tool in "$clang" "$linker"; do
    "$here/../../scripts/check-native-tool.sh" "$tool"
done

link() {
    case "${linker##*/}" in
        rust-lld) arch -arm64 "$linker" -flavor link "$@" ;;
        *) arch -arm64 "$linker" "$@" ;;
    esac
}

tmp=$(mktemp -d "${TMPDIR:-/tmp}/xenora-winsock-loopback.XXXXXX")
trap 'rm -rf "$tmp"' EXIT
cd "$tmp"

cat > kernel32.def <<'DEF'
LIBRARY kernel32.dll
EXPORTS
    CloseHandle
    CreateEventW
    CreateIoCompletionPort
    CreateThread
    CancelIoEx
    ExitProcess
    GetCurrentThreadId
    GetExitCodeThread
    GetLastError
    GetQueuedCompletionStatus
    GetQueuedCompletionStatusEx
    SetEvent
    WaitForSingleObject
DEF
cat > ws2_32.def <<'DEF'
LIBRARY ws2_32.dll
EXPORTS
    accept
    bind
    closesocket
    connect
    getsockname
    ioctlsocket
    listen
    recv
    recvfrom
    send
    sendto
    setsockopt
    socket
    WSACleanup
    WSAGetLastError
    WSAGetOverlappedResult
    WSAIoctl
    WSARecv
    WSARecvFrom
    WSASend
    WSASendTo
    WSASocketW
    WSAStartup
DEF
for module in kernel32 ws2_32; do
    link /lib "/def:$module.def" /machine:x64 "/out:$module.lib"
done

build() {
    name=$1
    shift
    arch -arm64 "$clang" --target=x86_64-pc-windows-msvc -std=c11 -O1 -Wall -Wextra -Werror \
        -ffreestanding -fno-builtin -fno-stack-protector -fno-vectorize -fno-slp-vectorize \
        "$@" -c "$here/winsock_loopback.c" -o guest.obj
    link /entry:entry /subsystem:console /nodefaultlib /timestamp:0 /machine:x64 \
        "/out:$out/$name.exe" guest.obj kernel32.lib ws2_32.lib
}
build winsock-loopback
build winsock-wsasocket-udp-witness -DWSASOCKET_UDP_WITNESS
build winsock-overlapped-witness -DOVERLAPPED_WITNESS

arch -arm64 "$clang" --target=x86_64-pc-windows-msvc -std=c11 -O1 -Wall -Wextra -Werror \
    -ffreestanding -fno-builtin -fno-stack-protector -fno-vectorize -fno-slp-vectorize \
    -c "$here/winsock_extension.c" -o extension.obj
link /entry:entry /subsystem:console /nodefaultlib /timestamp:0 /machine:x64 \
    "/out:$out/winsock-extension-witness.exe" extension.obj kernel32.lib ws2_32.lib
