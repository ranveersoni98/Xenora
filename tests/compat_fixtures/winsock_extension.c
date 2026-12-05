// SPDX-License-Identifier: GPL-3.0-or-later
// Original process-local Winsock extension-function witness. It uses no host
// network: every address is loopback and every endpoint is synthetic.
typedef unsigned char u8;
typedef unsigned short u16;
typedef unsigned int u32;
typedef unsigned long long u64;
#define IMPORT __declspec(dllimport)
#define INVALID_SOCKET ((u64)-1)
#define AF_INET 2
#define SOCK_STREAM 1
#define IPPROTO_TCP 6
#define WSA_FLAG_OVERLAPPED 1u
#define WSA_IO_PENDING 997u
#define WSA_IO_INCOMPLETE 996u
#define WSA_OPERATION_ABORTED 995u
#define SIO_GET_EXTENSION_FUNCTION_POINTER 0xc8000006u
#define SO_UPDATE_ACCEPT_CONTEXT 0x700bu
#define SO_UPDATE_CONNECT_CONTEXT 0x7010u

typedef struct { u16 family; u16 port; u32 address; u8 zero[8]; } sockaddr_in;
typedef struct { u32 len; char *buf; } wsabuf;
typedef struct { u64 internal; u64 internal_high; u64 offset; u64 event; } overlapped;
typedef int (*accept_ex_fn)(u64,u64,void*,u32,u32,u32,u32*,overlapped*);
typedef int (*connect_ex_fn)(u64,const sockaddr_in*,int,void*,u32,u32*,overlapped*);
typedef void (*get_addresses_fn)(void*,u32,u32,u32,sockaddr_in**,int*,sockaddr_in**,int*);

IMPORT __declspec(noreturn) void ExitProcess(u32 status);
IMPORT u64 CreateIoCompletionPort(u64 file, u64 existing, u64 key, u32 concurrency);
IMPORT int GetQueuedCompletionStatus(u64 port, u32 *bytes, u64 *key, overlapped **operation, u32 timeout);
IMPORT int CloseHandle(u64 handle);
IMPORT int CancelIoEx(u64 handle, overlapped *operation);
IMPORT u32 GetLastError(void);
IMPORT int WSAStartup(u16 version, void *data);
IMPORT int WSACleanup(void);
IMPORT int WSAGetLastError(void);
IMPORT u64 WSASocketW(int family, int type, int protocol, void *info, u32 group, u32 flags);
IMPORT int bind(u64 socket, const sockaddr_in *address, int length);
IMPORT int listen(u64 socket, int backlog);
IMPORT int getsockname(u64 socket, sockaddr_in *address, int *length);
IMPORT int closesocket(u64 socket);
IMPORT int WSAIoctl(u64 socket, u32 code, void *input, u32 input_len, void *output, u32 output_len, u32 *returned, void *overlapped, void *completion);
IMPORT int setsockopt(u64 socket, int level, int option, const void *value, int length);
IMPORT int send(u64 socket, const char *buffer, int length, int flags);
IMPORT int WSARecv(u64 socket, wsabuf *buffers, u32 count, u32 *received, u32 *flags, overlapped *operation, void *completion);
IMPORT int WSAGetOverlappedResult(u64 socket, overlapped *operation, u32 *bytes, int wait, u32 *flags);

static void require(int condition, u32 status) { if (!condition) ExitProcess(status); }
static u64 startup_data[51];
static const sockaddr_in loopback = {AF_INET, 0, 0x0100007fu, {0}};
static const u8 accept_guid[16] = {0xf1,0x7d,0x36,0xb5,0xac,0xcb,0xcf,0x11,0x95,0xca,0,0x80,0x5f,0x48,0xa1,0x92};
static const u8 connect_guid[16] = {0xb9,0x07,0xa2,0x25,0xf3,0xdd,0x60,0x46,0x8e,0xe9,0x76,0xe5,0x8c,0x74,0x06,0x3e};
static const u8 addrs_guid[16] = {0xf2,0x7d,0x36,0xb5,0xac,0xcb,0xcf,0x11,0x95,0xca,0,0x80,0x5f,0x48,0xa1,0x92};
static const u8 bad_guid[16] = {1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16};
static char first[] = "first";

static u64 extension(u64 socket, const u8 *guid, u32 status) {
    u64 pointer = 0;
    u32 returned = 0;
    require(WSAIoctl(socket, SIO_GET_EXTENSION_FUNCTION_POINTER, (void*)guid, 16,
                     &pointer, sizeof(pointer), &returned, 0, 0) == 0, status);
    require(pointer != 0 && returned == sizeof(pointer), status + 1);
    return pointer;
}

void entry(void) {
    require(WSAStartup(0x0202, startup_data) == 0, 1);
    u64 listener = WSASocketW(AF_INET, SOCK_STREAM, IPPROTO_TCP, 0, 0, WSA_FLAG_OVERLAPPED);
    u64 client = WSASocketW(AF_INET, SOCK_STREAM, IPPROTO_TCP, 0, 0, WSA_FLAG_OVERLAPPED);
    u64 accepted = WSASocketW(AF_INET, SOCK_STREAM, IPPROTO_TCP, 0, 0, WSA_FLAG_OVERLAPPED);
    require(listener != INVALID_SOCKET && client != INVALID_SOCKET && accepted != INVALID_SOCKET, 2);
    u64 unknown = 0;
    u32 returned = 0;
    require(WSAIoctl(listener, SIO_GET_EXTENSION_FUNCTION_POINTER, (void*)bad_guid, 16,
                     &unknown, sizeof(unknown), &returned, 0, 0) == -1, 3);
    accept_ex_fn accept_ex = (accept_ex_fn)extension(listener, accept_guid, 4);
    connect_ex_fn connect_ex = (connect_ex_fn)extension(client, connect_guid, 6);
    get_addresses_fn get_addresses = (get_addresses_fn)extension(listener, addrs_guid, 8);

    require(bind(listener, &loopback, sizeof(loopback)) == 0, 10);
    require(bind(client, &loopback, sizeof(loopback)) == 0, 11);
    require(listen(listener, 2) == 0, 12);
    sockaddr_in destination;
    int length = sizeof(destination);
    require(getsockname(listener, &destination, &length) == 0 && destination.port != 0, 13);
    const u64 key = 0x413243534f434b45ull;
    u64 port = CreateIoCompletionPort(INVALID_SOCKET, 0, 0, 1);
    require(port != 0, 14);
    require(CreateIoCompletionPort(listener, port, key, 0) == port, 15);

    static overlapped accept_op;
    static overlapped connect_op;
    static overlapped receive_op;
    static u8 output[5 + 32 + 32];
    u32 bytes = 0;
    require(accept_ex(listener, accepted, output, 5, 32, 32, &bytes, &accept_op) == 0, 16);
    require(WSAGetLastError() == WSA_IO_PENDING, 17);
    require(connect_ex(client, &destination, sizeof(destination), 0, 0, &bytes, &connect_op) != 0, 18);
    require(bytes == 0, 19);
    // A nonzero receive length means the connection alone must not complete
    // AcceptEx: the first peer data is still required.
    require(WSAGetOverlappedResult(listener, &accept_op, &bytes, 0, 0) == 0, 38);
    require(WSAGetLastError() == WSA_IO_INCOMPLETE, 39);
    require(send(client, first, 5, 0) == 5, 40);

    u32 completed = 0;
    u64 completion_key = 0;
    overlapped *operation = 0;
    require(GetQueuedCompletionStatus(port, &completed, &completion_key, &operation, 5000), 20);
    require(completed == 5 && completion_key == key && operation == &accept_op, 21);
    require(accept_op.internal == 0 && accept_op.internal_high == 5, 22);
    for (u32 index = 0; index < 5; ++index)
        require(output[index] == first[index], 23);
    sockaddr_in *local = 0, *remote = 0;
    int local_len = 0, remote_len = 0;
    get_addresses(output, 5, 32, 32, &local, &local_len, &remote, &remote_len);
    require(local_len == 16 && remote_len == 16 && local != 0 && remote != 0, 24);
    require(local->family == AF_INET && remote->family == AF_INET && local->port == destination.port, 25);
    require(setsockopt(accepted, 0xffff, SO_UPDATE_ACCEPT_CONTEXT, &listener, sizeof(listener)) == 0, 26);
    require(setsockopt(client, 0xffff, SO_UPDATE_CONNECT_CONTEXT, 0, 0) == 0, 27);

    require(CancelIoEx(accepted, 0) == 0, 41);
    require(GetLastError() == 1168, 42);

    wsabuf receive_buffer = {5, (char*)output};
    u32 flags = 0;
    require(WSARecv(accepted, &receive_buffer, 1, 0, &flags, &receive_op, 0) == -1, 28);
    require(WSAGetLastError() == WSA_IO_PENDING, 29);
    require(WSAGetOverlappedResult(accepted, &receive_op, &completed, 0, &flags) == 0, 30);
    require(WSAGetLastError() == WSA_IO_INCOMPLETE, 31);
    require(CancelIoEx(accepted, &receive_op) != 0, 32);
    require(WSAGetOverlappedResult(accepted, &receive_op, &completed, 0, &flags) == 0, 33);
    require(WSAGetLastError() == WSA_OPERATION_ABORTED, 34);

    require(closesocket(client) == 0 && closesocket(accepted) == 0 && closesocket(listener) == 0, 35);
    require(CloseHandle(port), 36);
    require(WSACleanup() == 0, 37);
    ExitProcess(0);
}
