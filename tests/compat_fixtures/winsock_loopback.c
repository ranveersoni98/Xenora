// SPDX-License-Identifier: GPL-3.0-or-later

// Original process-local Win64 socket fixtures. Addresses and payloads are
// authored here; neither fixture needs a host socket, DNS or external traffic.
typedef unsigned char u8;
typedef unsigned short u16;
typedef unsigned int u32;
typedef unsigned long long u64;
#define IMPORT __declspec(dllimport)
#define INVALID_SOCKET ((u64)-1)
#define AF_INET 2
#define SOCK_STREAM 1
#define SOCK_DGRAM 2
#define IPPROTO_TCP 6
#define IPPROTO_UDP 17
#define FIONBIO 0x8004667eu
#define WSAEWOULDBLOCK 10035
#define WSA_IO_PENDING 997
#define WSA_FLAG_OVERLAPPED 1u
#define STREAM_WINDOW_BYTES 65536u
#define WAIT_TIMEOUT_MS 5000u
#define WAIT_TIMEOUT 258u

// Win64 sockaddr_in and WSADATA layouts. The latter is only an output area.
typedef struct {
    u16 family;
    u16 port;
    u32 address;
    u8 zero[8];
} sockaddr_in;
_Static_assert(sizeof(sockaddr_in) == 16, "sockaddr_in size");
static u64 startup_data[51];

typedef struct {
    u32 len;
    char *buf;
} wsabuf;
typedef struct {
    u64 internal;
    u64 internal_high;
    u64 offset;
    u64 event;
} overlapped;
typedef struct {
    u64 key;
    overlapped *operation;
    u64 internal;
    u32 bytes;
} completion_entry;
_Static_assert(sizeof(completion_entry) == 32, "OVERLAPPED_ENTRY size");
_Static_assert(sizeof(wsabuf) == 16, "WSABUF size");
_Static_assert(sizeof(overlapped) == 32, "OVERLAPPED size");

IMPORT __declspec(noreturn) void ExitProcess(u32 status);
IMPORT u64 CreateEventW(void *security, int manual, int initial, const u16 *name);
IMPORT int SetEvent(u64 event);
IMPORT u64 CreateThread(void *security, u64 stack, u32 (*worker)(void *), void *arg,
                        u32 flags, u32 *id);
IMPORT u32 GetCurrentThreadId(void);
IMPORT u32 WaitForSingleObject(u64 handle, u32 timeout);
IMPORT int GetExitCodeThread(u64 thread, u32 *code);
IMPORT int CloseHandle(u64 handle);
IMPORT u64 CreateIoCompletionPort(u64 file, u64 existing, u64 key, u32 concurrency);
IMPORT int GetQueuedCompletionStatus(u64 port, u32 *bytes, u64 *key,
                                     overlapped **operation, u32 timeout);
IMPORT int GetQueuedCompletionStatusEx(u64 port, completion_entry *entries, u32 count,
                                       u32 *removed, u32 timeout, int alertable);
IMPORT u32 GetLastError(void);
IMPORT int WSAStartup(u16 version, void *data);
IMPORT int WSACleanup(void);
IMPORT int WSAGetLastError(void);
IMPORT u64 WSASocketW(int family, int type, int protocol, void *info, u32 group, u32 flags);
IMPORT u64 socket(int family, int type, int protocol);
IMPORT int bind(u64 socket, const sockaddr_in *address, int length);
IMPORT int listen(u64 socket, int backlog);
IMPORT int connect(u64 socket, const sockaddr_in *address, int length);
IMPORT u64 accept(u64 socket, sockaddr_in *address, int *length);
IMPORT int getsockname(u64 socket, sockaddr_in *address, int *length);
IMPORT int ioctlsocket(u64 socket, u32 command, u32 *argument);
IMPORT int send(u64 socket, const char *buffer, int length, int flags);
IMPORT int recv(u64 socket, char *buffer, int length, int flags);
IMPORT int sendto(u64 socket, const char *buffer, int length, int flags,
                  const sockaddr_in *address, int address_length);
IMPORT int recvfrom(u64 socket, char *buffer, int length, int flags,
                    sockaddr_in *address, int *address_length);
IMPORT int closesocket(u64 socket);
IMPORT int WSARecv(u64 socket, wsabuf *buffers, u32 count, u32 *received,
                   u32 *flags, overlapped *operation, void *completion);
IMPORT int WSASend(u64 socket, wsabuf *buffers, u32 count, u32 *sent,
                   u32 flags, overlapped *operation, void *completion);
IMPORT int WSARecvFrom(u64 socket, wsabuf *buffers, u32 count, u32 *received,
                       u32 *flags, sockaddr_in *source, int *source_length,
                       overlapped *operation, void *completion);
IMPORT int WSASendTo(u64 socket, wsabuf *buffers, u32 count, u32 *sent,
                     u32 flags, const sockaddr_in *destination, int destination_length,
                     overlapped *operation, void *completion);
IMPORT int WSAGetOverlappedResult(u64 socket, overlapped *operation, u32 *bytes,
                                  int wait, u32 *flags);

// Literal network-order 127.0.0.1. A port of zero requests an ephemeral port.
static const sockaddr_in loopback = {AF_INET, 0, 0x0100007fu, {0}};
static char payload[] = "xenora\0loopback";
static char second_payload[] = "completion";
static u64 peer;
static u64 ready;
static u64 proceed;
static u32 main_id;

static void require(int condition, u32 status) {
    if (!condition)
        ExitProcess(status);
}

static int equal_bytes(const char *left, const char *right, u32 count) {
    for (u32 index = 0; index < count; ++index)
        if (left[index] != right[index])
            return 0;
    return 1;
}

static int same_address(const sockaddr_in *left, const sockaddr_in *right) {
    return left->family == right->family && left->address == right->address &&
           left->port == right->port;
}

static void local_address(u64 socket, sockaddr_in *address, u32 status) {
    int length = sizeof(*address);
    require(getsockname(socket, address, &length) == 0, status);
    require(length == sizeof(*address) && address->family == AF_INET &&
            address->address == loopback.address && address->port != 0, status);
}

#ifndef OVERLAPPED_WITNESS
static u32 worker(void *argument) {
    (void)argument;
    char input[sizeof(payload)];
    require(GetCurrentThreadId() != main_id, 20);
    u32 nonblocking = 1;
    require(ioctlsocket(peer, FIONBIO, &nonblocking) == 0, 21);
    require(recv(peer, input, sizeof(input), 0) == -1, 22);
    require(WSAGetLastError() == WSAEWOULDBLOCK, 23);
    require(SetEvent(ready), 24);
    require(WaitForSingleObject(proceed, WAIT_TIMEOUT_MS) == 0, 25);
    // This tiny authored payload is sent once in the deterministic loopback model.
    // The exact count is a synthetic fixture assertion, not a general TCP guarantee.
    require(recv(peer, input, sizeof(input), 0) == sizeof(input), 26);
    require(equal_bytes(input, payload, sizeof(input)), 27);
    require(send(peer, input, sizeof(input), 0) == sizeof(input), 28);
    require(closesocket(peer) == 0, 29);
    return 0;
}

static void datagrams(void) {
#ifdef WSASOCKET_UDP_WITNESS
    // Preserve the extended socket-creation ABI as its own opt-in witness.
    // Each refusal records the exact error from the call that failed.
    u64 reader = WSASocketW(AF_INET, SOCK_DGRAM, IPPROTO_UDP, 0, 0, 0);
    if (reader == INVALID_SOCKET)
        ExitProcess(100000u + (u32)WSAGetLastError());
    u64 writer = WSASocketW(AF_INET, SOCK_DGRAM, IPPROTO_UDP, 0, 0, 0);
    if (writer == INVALID_SOCKET)
        ExitProcess(200000u + (u32)WSAGetLastError());
#else
    // The baseline exercises the separately documented legacy creation path.
    u64 reader = socket(AF_INET, SOCK_DGRAM, IPPROTO_UDP);
    require(reader != INVALID_SOCKET, 40);
    u64 writer = socket(AF_INET, SOCK_DGRAM, IPPROTO_UDP);
    require(writer != INVALID_SOCKET, 52);
#endif
    require(bind(reader, &loopback, sizeof(loopback)) == 0, 41);
    require(bind(writer, &loopback, sizeof(loopback)) == 0, 42);
    sockaddr_in destination, source, observed;
    local_address(reader, &destination, 43);
    local_address(writer, &source, 44);
    require(sendto(writer, payload, sizeof(payload), 0, &destination, sizeof(destination)) == sizeof(payload), 45);
    require(sendto(writer, second_payload, sizeof(second_payload), 0, &destination, sizeof(destination)) == sizeof(second_payload), 46);
    char input[sizeof(payload) + sizeof(second_payload)];
    int address_length = sizeof(observed);
    require(recvfrom(reader, input, sizeof(input), 0, &observed, &address_length) == sizeof(payload), 47);
    require(address_length == sizeof(observed) && same_address(&source, &observed) &&
            equal_bytes(input, payload, sizeof(payload)), 48);
    address_length = sizeof(observed);
    require(recvfrom(reader, input, sizeof(input), 0, &observed, &address_length) == sizeof(second_payload), 49);
    require(address_length == sizeof(observed) && same_address(&source, &observed) &&
            equal_bytes(input, second_payload, sizeof(second_payload)), 50);
    require(closesocket(writer) == 0 && closesocket(reader) == 0, 51);
}
#else
// Two separate phases guarantee that the receive is issued before any peer
// data and the send is verified on the other socket after its completion.
static u32 worker(void *argument) {
    (void)argument;
    require(GetCurrentThreadId() != main_id, 70);
    require(SetEvent(ready), 71);
    require(WaitForSingleObject(proceed, WAIT_TIMEOUT_MS) == 0, 72);
    require(send(peer, payload, sizeof(payload), 0) == sizeof(payload), 73);
    return 0;
}

static void check_completion(u64 port, u64 expected_key, overlapped *expected,
                             u32 expected_bytes, u32 status) {
    u32 bytes = 0;
    u64 key = 0;
    overlapped *operation = 0;
    require(GetQueuedCompletionStatus(port, &bytes, &key, &operation, WAIT_TIMEOUT_MS), status);
    require(bytes == expected_bytes && key == expected_key && operation == expected, status + 1);
}

static overlapped receive_operation;
static overlapped send_operation;
static char receive_data[sizeof(payload)];
static overlapped batch_operations[2];
static overlapped flow_operations[2];
static u8 window_payload[STREAM_WINDOW_BYTES];

static void check_empty_port(u64 port, u32 status) {
    u32 bytes = 0;
    u64 key = 0;
    overlapped *operation = &receive_operation;
    require(!GetQueuedCompletionStatus(port, &bytes, &key, &operation, 0), status);
    require(operation == 0 && GetLastError() == WAIT_TIMEOUT, status + 1);
}

static void check_batch(u64 port, u64 key, u64 client) {
    wsabuf buffers[2] = {{sizeof(payload), payload}, {sizeof(second_payload), second_payload}};
    for (u32 index = 0; index < 2; ++index) {
        int result = WSASend(client, &buffers[index], 1, 0, 0, &batch_operations[index], 0);
        require(result == 0 || (result == -1 && WSAGetLastError() == WSA_IO_PENDING), 82 + index);
    }
    u32 seen = 0;
    for (u32 batch = 0; batch < 2 && seen != 3; ++batch) {
        completion_entry entries[2];
        u32 removed = 0;
        require(GetQueuedCompletionStatusEx(port, entries, 2, &removed, WAIT_TIMEOUT_MS, 0), 84);
        require(removed > 0 && removed <= 2, 85);
        for (u32 index = 0; index < removed; ++index) {
            completion_entry *entry = &entries[index];
            require(entry->key == key, 86);
            if (entry->operation == &batch_operations[0]) {
                require((seen & 1) == 0 && entry->bytes == sizeof(payload), 87);
                seen |= 1;
            } else {
                require(entry->operation == &batch_operations[1], 88);
                require((seen & 2) == 0 && entry->bytes == sizeof(second_payload), 89);
                seen |= 2;
            }
            // GQCSEx can succeed even if an individual operation failed.
            // STATUS_SUCCESS is zero in the returned OVERLAPPED status.
            require(entry->operation->internal == 0, 99);
        }
    }
    require(seen == 3, 90);
    char input[sizeof(payload) + sizeof(second_payload)];
    // Both sends have completed. Check the combined deterministic byte stream.
    require(recv(peer, input, sizeof(input), 0) == sizeof(input), 91);
    require(equal_bytes(input, payload, sizeof(payload)) &&
            equal_bytes(input + sizeof(payload), second_payload, sizeof(second_payload)), 92);
}

static void datagram_overlapped(void) {
    u64 reader = WSASocketW(AF_INET, SOCK_DGRAM, IPPROTO_UDP, 0, 0, WSA_FLAG_OVERLAPPED);
    require(reader != INVALID_SOCKET, 100);
    u64 writer = WSASocketW(AF_INET, SOCK_DGRAM, IPPROTO_UDP, 0, 0, WSA_FLAG_OVERLAPPED);
    require(writer != INVALID_SOCKET, 101);
    require(bind(reader, &loopback, sizeof(loopback)) == 0, 102);
    require(bind(writer, &loopback, sizeof(loopback)) == 0, 103);
    sockaddr_in destination, expected_source, observed;
    local_address(reader, &destination, 104);
    local_address(writer, &expected_source, 105);
    const u64 completion_key = 0x444741524f4c4150ull;
    u64 port = CreateIoCompletionPort(INVALID_SOCKET, 0, 0, 1);
    require(port != 0, 106);
    require(CreateIoCompletionPort(reader, port, completion_key, 0) == port, 107);

    overlapped receive_op = {0};
    overlapped send_op = {0};
    char input[sizeof(payload)];
    wsabuf receive_buffer = {sizeof(input), input};
    u32 flags = 0;
    int source_length = sizeof(observed);
    int result = WSARecvFrom(reader, &receive_buffer, 1, 0, &flags,
                             &observed, &source_length, &receive_op, 0);
    require(result == -1, 108);
    require(WSAGetLastError() == WSA_IO_PENDING, 109);

    wsabuf send_buffer = {sizeof(payload), payload};
    u32 sent = 0;
    result = WSASendTo(writer, &send_buffer, 1, &sent, 0,
                       &destination, sizeof(destination), &send_op, 0);
    require(result == 0 && sent == sizeof(payload), 110);
    require(send_op.internal == 0 && send_op.internal_high == sizeof(payload), 111);
    check_completion(port, completion_key, &receive_op, sizeof(payload), 112);
    require(equal_bytes(input, payload, sizeof(payload)), 114);
    require(source_length == sizeof(observed) && same_address(&expected_source, &observed), 115);
    u32 completed = 0;
    require(WSAGetOverlappedResult(reader, &receive_op, &completed, 0, &flags) != 0, 116);
    require(completed == sizeof(payload) && flags == 0, 117);
    require(closesocket(writer) == 0 && closesocket(reader) == 0 && CloseHandle(port), 118);
}

static void check_flow_control_send(u64 port, u64 key, u64 client) {
    wsabuf fill = {STREAM_WINDOW_BYTES, (char*)window_payload};
    int result = WSASend(client, &fill, 1, 0, 0, &flow_operations[0], 0);
    require(result == 0, 120);
    check_completion(port, key, &flow_operations[0], STREAM_WINDOW_BYTES, 121);

    wsabuf blocked = {sizeof(second_payload), second_payload};
    result = WSASend(client, &blocked, 1, 0, 0, &flow_operations[1], 0);
    require(result == -1, 123);
    require(WSAGetLastError() == WSA_IO_PENDING, 124);
    check_empty_port(port, 125);
    char byte = 0;
    require(recv(peer, &byte, 1, 0) == 1, 127);
    // One byte of window accepts only the first byte of the pending send;
    // the overlapped operation still must not complete before its whole
    // buffer image has been consumed.
    check_empty_port(port, 129);
    char rest[sizeof(second_payload) - 1];
    require(recv(peer, rest, sizeof(rest), 0) == sizeof(rest), 131);
    check_completion(port, key, &flow_operations[1], sizeof(second_payload), 132);
}

static void async_roundtrip(u64 client) {
    const u64 completion_key = 0x1020304050607080ull;
    u64 port = CreateIoCompletionPort(INVALID_SOCKET, 0, 0, 1);
    require(port != 0, 61);
    require(CreateIoCompletionPort(client, port, completion_key, 0) == port, 62);
    u64 receive_event = CreateEventW(0, 1, 0, 0);
    require(receive_event != 0 && (receive_event & 1) == 0, 95);
    receive_operation.event = receive_event;
    wsabuf receive_buffer = {sizeof(receive_data), receive_data};
    u32 flags = 0;
    require(WSARecv(client, &receive_buffer, 1, 0, &flags, &receive_operation, 0) == -1, 63);
    require(WSAGetLastError() == WSA_IO_PENDING, 64);
    check_empty_port(port, 80);
    require(WaitForSingleObject(receive_event, 0) == WAIT_TIMEOUT, 96);
    require(SetEvent(proceed), 65);
    // fWait parks this guest thread in the scheduler until the worker's send
    // completes the pending receive; it is not a host sleep or spin.
    u32 waited_bytes = 0;
    require(WSAGetOverlappedResult(client, &receive_operation, &waited_bytes, 1, &flags) != 0, 134);
    require(waited_bytes == sizeof(payload) && flags == 0, 135);
    check_completion(port, completion_key, &receive_operation, sizeof(payload), 66);
    require(equal_bytes(receive_data, payload, sizeof(payload)), 68);
    require(WaitForSingleObject(receive_event, 0) == 0, 97);
    require(CloseHandle(receive_event), 98);
    wsabuf send_buffer = {sizeof(second_payload), second_payload};
    int result = WSASend(client, &send_buffer, 1, 0, 0, &send_operation, 0);
    require(result == 0 || (result == -1 && WSAGetLastError() == WSA_IO_PENDING), 74);
    check_completion(port, completion_key, &send_operation, sizeof(second_payload), 75);
    char input[sizeof(second_payload)];
    require(recv(peer, input, sizeof(input), 0) == sizeof(input), 77);
    require(equal_bytes(input, second_payload, sizeof(input)), 78);
    check_batch(port, completion_key, client);
    check_flow_control_send(port, completion_key, client);
    check_empty_port(port, 93);
    require(closesocket(peer) == 0 && CloseHandle(port), 79);
}
#endif

void entry(void) {
    require(WSAStartup(0x0202, startup_data) == 0, 1);
    main_id = GetCurrentThreadId();
    require(main_id != 0, 2);
    u64 listener = WSASocketW(AF_INET, SOCK_STREAM, IPPROTO_TCP, 0, 0, 0);
    require(listener != INVALID_SOCKET, 3);
#ifdef OVERLAPPED_WITNESS
    u64 client = WSASocketW(AF_INET, SOCK_STREAM, IPPROTO_TCP, 0, 0, WSA_FLAG_OVERLAPPED);
    require(client != INVALID_SOCKET, 60);
#else
    u64 client = WSASocketW(AF_INET, SOCK_STREAM, IPPROTO_TCP, 0, 0, 0);
    require(client != INVALID_SOCKET, 4);
#endif
    require(bind(listener, &loopback, sizeof(loopback)) == 0, 5);
    require(listen(listener, 1) == 0, 6);
    sockaddr_in destination, source, observed;
    local_address(listener, &destination, 7);
    require(connect(client, &destination, sizeof(destination)) == 0, 8);
    local_address(client, &source, 9);
    int address_length = sizeof(observed);
    peer = accept(listener, &observed, &address_length);
    require(peer != INVALID_SOCKET, 10);
    require(address_length == sizeof(observed) && same_address(&source, &observed), 11);
    ready = CreateEventW(0, 1, 0, 0);
    proceed = CreateEventW(0, 1, 0, 0);
    require(ready != 0 && proceed != 0, 12);
    u32 worker_id = 0;
    u64 thread = CreateThread(0, 0, worker, 0, 0, &worker_id);
    require(thread != 0 && worker_id != 0 && worker_id != main_id, 13);
    require(WaitForSingleObject(ready, WAIT_TIMEOUT_MS) == 0, 14);
#ifdef OVERLAPPED_WITNESS
    async_roundtrip(client);
    datagram_overlapped();
#else
    require(send(client, payload, sizeof(payload), 0) == sizeof(payload), 15);
    require(SetEvent(proceed), 16);
#endif
    require(WaitForSingleObject(thread, WAIT_TIMEOUT_MS) == 0, 17);
    u32 worker_status = 1;
    require(GetExitCodeThread(thread, &worker_status) && worker_status == 0, 18);
#ifndef OVERLAPPED_WITNESS
    char echo[sizeof(payload)];
    require(recv(client, echo, sizeof(echo), 0) == sizeof(echo), 30);
    require(equal_bytes(echo, payload, sizeof(echo)), 31);
    require(recv(client, echo, sizeof(echo), 0) == 0, 32);
    datagrams();
#endif
    require(closesocket(client) == 0 && closesocket(listener) == 0, 33);
    require(CloseHandle(thread) && CloseHandle(ready) && CloseHandle(proceed), 34);
    require(WSACleanup() == 0, 35);
    ExitProcess(0);
}
