// SPDX-License-Identifier: GPL-3.0-or-later
// Original freestanding x64 witness for Xenora's local XUser/XGameSave subset.
typedef unsigned char u8;
typedef unsigned int u32;
typedef unsigned long long u64;

#define IMPORT __declspec(dllimport)
#define CHECK(condition, status) do { if (!(condition)) ExitProcess(status); } while (0)
#define E_FILE_NOT_FOUND 0x80070002u
#define E_INVALIDARG 0x80070057u
#define E_INSUFFICIENT_BUFFER 0x8007007au
#define E_GS_INVALID_CONTAINER_NAME 0x80830001u
#define E_GS_PROVIDED_BUFFER_TOO_SMALL 0x80830007u
#define E_GS_BLOB_NOT_FOUND 0x80830008u
#define E_GS_HANDLE_EXPIRED 0x8083000du

typedef struct {
    u64 queue;
    u64 context;
    u64 callback;
    u8 internal[32];
} XAsyncBlock;

typedef struct {
    const char *name;
    const char *display_name;
    u32 blob_count;
    u32 padding0;
    u64 total_size;
    u64 last_modified;
    u8 needs_sync;
} XGameSaveContainerInfo;

typedef struct {
    const char *name;
    u32 size;
    u32 padding0;
} XGameSaveBlobInfo;

typedef struct {
    XGameSaveBlobInfo info;
    u8 *data;
} XGameSaveBlob;

#define OFFSETOF(type, field) __builtin_offsetof(type, field)
_Static_assert(sizeof(XAsyncBlock) == 56, "XAsyncBlock Win64 layout");
_Static_assert(sizeof(XGameSaveContainerInfo) == 48, "container-info Win64 size");
_Static_assert(OFFSETOF(XGameSaveContainerInfo, blob_count) == 16, "container-info blobCount offset");
_Static_assert(OFFSETOF(XGameSaveContainerInfo, total_size) == 24, "container-info totalSize offset");
_Static_assert(OFFSETOF(XGameSaveContainerInfo, last_modified) == 32, "container-info time offset");
_Static_assert(OFFSETOF(XGameSaveContainerInfo, needs_sync) == 40, "container-info needsSync offset");
_Static_assert(sizeof(XGameSaveBlobInfo) == 16, "blob-info Win64 size");
_Static_assert(OFFSETOF(XGameSaveBlobInfo, size) == 8, "blob-info size offset");
_Static_assert(sizeof(XGameSaveBlob) == 24, "blob Win64 size");
_Static_assert(OFFSETOF(XGameSaveBlob, data) == 16, "blob data offset");

IMPORT u32 XGameRuntimeInitialize(void);
IMPORT void XGameRuntimeUninitialize(void);
IMPORT u32 XTaskQueueCreate(u32 work_mode, u32 completion_mode, u64 *queue);
IMPORT void XTaskQueueCloseHandle(u64 queue);
IMPORT u32 XUserAddAsync(u64 options, XAsyncBlock *async);
IMPORT u32 XUserAddResult(XAsyncBlock *async, u64 *user);
IMPORT u32 XUserGetId(u64 user, u64 *id);
IMPORT u32 XUserGetLocalId(u64 user, u64 *id);
IMPORT u32 XUserGetGamertag(u64 user, u32 component, u64 size, char *buffer, u64 *used);
IMPORT u32 XUserDuplicateHandle(u64 user, u64 *duplicate);
IMPORT void XUserCloseHandle(u64 user);
IMPORT u32 XGameSaveInitializeProvider(u64 user, const char *configuration, int sync_on_demand, u64 *provider);
IMPORT u32 XGameSaveInitializeProviderAsync(u64 user, const char *configuration, int sync_on_demand, XAsyncBlock *async);
IMPORT u32 XGameSaveInitializeProviderResult(XAsyncBlock *async, u64 *provider);
IMPORT void XGameSaveCloseProvider(u64 provider);
IMPORT u32 XGameSaveCreateContainer(u64 provider, const char *name, u64 *container);
IMPORT void XGameSaveCloseContainer(u64 container);
IMPORT u32 XGameSaveDeleteContainer(u64 provider, const char *name);
IMPORT u32 XGameSaveCreateUpdate(u64 container, const char *display_name, u64 *update);
IMPORT void XGameSaveCloseUpdate(u64 update);
IMPORT u32 XGameSaveSubmitBlobWrite(u64 update, const char *name, const void *data, u64 size);
IMPORT u32 XGameSaveSubmitBlobDelete(u64 update, const char *name);
IMPORT u32 XGameSaveSubmitUpdate(u64 update);
IMPORT u32 XGameSaveSubmitUpdateAsync(u64 update, XAsyncBlock *async);
IMPORT u32 XGameSaveSubmitUpdateResult(XAsyncBlock *async);
IMPORT u32 XGameSaveGetRemainingQuota(u64 provider, u64 *remaining);
IMPORT u32 XGameSaveGetRemainingQuotaAsync(u64 provider, XAsyncBlock *async);
IMPORT u32 XGameSaveGetRemainingQuotaResult(XAsyncBlock *async, u64 *remaining);
IMPORT u32 XGameSaveEnumerateContainerInfo(u64 provider, void *context, int (*callback)(const XGameSaveContainerInfo *, void *));
IMPORT u32 XGameSaveEnumerateContainerInfoByName(u64 provider, const char *prefix, void *context, int (*callback)(const XGameSaveContainerInfo *, void *));
IMPORT u32 XGameSaveGetContainerInfo(u64 provider, const char *name, void *context, int (*callback)(const XGameSaveContainerInfo *, void *));
IMPORT u32 XGameSaveEnumerateBlobInfo(u64 container, void *context, int (*callback)(const XGameSaveBlobInfo *, void *));
IMPORT u32 XGameSaveEnumerateBlobInfoByName(u64 container, const char *prefix, void *context, int (*callback)(const XGameSaveBlobInfo *, void *));
IMPORT u32 XGameSaveReadBlobData(u64 container, const char **names, u32 *count, u64 size, void *buffer);
IMPORT u32 XGameSaveReadBlobDataAsync(u64 container, const char **names, u32 count, XAsyncBlock *async);
IMPORT u32 XGameSaveReadBlobDataResult(XAsyncBlock *async, u64 size, void *buffer, u32 *count);
IMPORT u32 XGameSaveDeleteContainerAsync(u64 provider, const char *name, XAsyncBlock *async);
IMPORT u32 XGameSaveDeleteContainerResult(XAsyncBlock *async);
#if XENORA_SAVE_HANDLE_WITNESS
IMPORT u64 OpenHandleCount(void);
#define CHECK_HANDLES(count, status) CHECK(OpenHandleCount() == (count), status)
#else
#define CHECK_HANDLES(count, status) ((void)0)
#endif
IMPORT __declspec(noreturn) void ExitProcess(u32 status);
#if !XENORA_SAVE_HANDLE_WITNESS
IMPORT u32 GetEnvironmentVariableA(const char *name, char *buffer, u32 capacity);
IMPORT u64 GetStdHandle(u32 which);
IMPORT int WriteConsoleA(u64 handle, const void *bytes, u32 count, u32 *written, void *reserved);
#endif

static const char slot_name[] = "slot1";
static const char async_slot_name[] = "asyncslot";
static const char slot_prefix[] = "slot";
static const char player_prefix[] = "play";
static const char display_name[] = "Slot One";
static const char player_name[] = "player";
static const char inventory_name[] = "inventory";
static const char changed_name[] = "changed";
static const char absent_name[] = "absent";
static const char bad_name[] = "../escape";
static const char obsolete_name[] = "obsolete";
static const char config[] = "xenora-xgamesave-fixture";
#if !XENORA_SAVE_HANDLE_WITNESS
static char configuration_override[512];
#endif
static const u8 player_bytes[16] = {0x10,0x32,0x54,0x76,0x98,0xba,0xdc,0xfe,0,1,2,3,4,5,6,7};
static const u8 inventory_bytes[13] = {0xa0,0x91,0x82,0x73,0x64,0x55,0x46,0x37,0x28,0x19,0x0a,0xfb,0xec};
static XAsyncBlock user_block;
static XAsyncBlock provider_block;
static XAsyncBlock submit_block;
static XAsyncBlock quota_block;
static XAsyncBlock read_block;
static XAsyncBlock delete_block;
static u8 blob_buffer[4096];
static u8 small_buffer[8];

static int same_bytes(const u8 *left, const u8 *right, u64 count) {
    for (u64 index = 0; index < count; index += 1)
        if (left[index] != right[index]) return 0;
    return 1;
}
static int same_text(const char *left, const char *right) {
    while (*left != 0 && *left == *right) { left += 1; right += 1; }
    return *left == *right;
}

static u64 open_user(void) {
    u64 user = 0, id = 0, local = 0, duplicate = 0, used = 0;
    char gamertag[97];
    CHECK(XUserAddAsync(1, &user_block) == 0, 10);
    CHECK(XUserAddResult(&user_block, &user) == 0 && user != 0, 11);
    CHECK(XUserGetId(user, &id) == 0 && id != 0, 12);
    CHECK(XUserGetLocalId(user, &local) == 0 && local != 0, 13);
    CHECK(XUserGetGamertag(user, 0, sizeof(gamertag), gamertag, &used) == 0 && used > 1 && used <= sizeof(gamertag), 14);
    CHECK(XUserDuplicateHandle(user, &duplicate) == 0 && duplicate != user, 15);
    XUserCloseHandle(duplicate);
    return user;
}

static u64 open_provider(u64 user) {
    u64 provider = 0;
    const char *configuration = config;
#if !XENORA_SAVE_HANDLE_WITNESS
    u32 count = GetEnvironmentVariableA("XENORA_TEST_SAVE_SCID", configuration_override,
                                       sizeof(configuration_override));
    CHECK(count < sizeof(configuration_override), 22);
    if (count != 0) configuration = configuration_override;
#endif
    CHECK(XGameRuntimeInitialize() == 0, 20);
    CHECK(XGameSaveInitializeProvider(user, configuration, 0, &provider) == 0 && provider != 0, 21);
    return provider;
}

void write_entry(void) {
    // Use a manual queue for user sign-in so this handle-count witness does
    // not initialize the runtime-owned process queue.
    u64 queue = 0;
    CHECK(XGameRuntimeInitialize() == 0, 42);
    CHECK(XTaskQueueCreate(0, 0, &queue) == 0 && queue != 0, 43);
    user_block.queue = queue;
    u64 user = open_user();
    XTaskQueueCloseHandle(queue);
    CHECK_HANDLES(1, 44);
    u64 provider = open_provider(user);
    u64 container = 0, update = 0, quota_before = 0, quota_after = 0;
    CHECK(XGameSaveCreateContainer(provider, slot_name, &container) == 0 && container != 0, 30);
    CHECK(XGameSaveCreateUpdate(container, display_name, &update) == 0 && update != 0, 31);
    CHECK_HANDLES(4, 37);
    CHECK(XGameSaveSubmitBlobWrite(update, player_name, player_bytes, sizeof(player_bytes)) == 0, 32);
    CHECK(XGameSaveSubmitBlobWrite(update, inventory_name, inventory_bytes, sizeof(inventory_bytes)) == 0, 33);
    CHECK(XGameSaveGetRemainingQuota(provider, &quota_before) == 0, 34);
    CHECK(XGameSaveSubmitUpdate(update) == 0, 35);
    CHECK_HANDLES(3, 38);
    CHECK(XGameSaveGetRemainingQuota(provider, &quota_after) == 0 && quota_after < quota_before, 36);
    XGameSaveCloseContainer(container);
    CHECK_HANDLES(2, 39);
    XGameSaveCloseProvider(provider);
    CHECK_HANDLES(1, 40);
    XUserCloseHandle(user);
    CHECK_HANDLES(0, 41);
    XGameRuntimeUninitialize();
    ExitProcess(0);
}

struct enumeration {
    u32 count;
    u32 bad;
    int stop;
};

static int container_callback(const XGameSaveContainerInfo *info, void *opaque) {
    struct enumeration *state = opaque;
    state->count += 1;
    if (!same_text(info->name, slot_name) || !same_text(info->display_name, display_name) || info->blob_count != 2 || info->total_size == 0)
        state->bad = 1;
    return !state->stop;
}
static int blob_callback(const XGameSaveBlobInfo *info, void *opaque) {
    struct enumeration *state = opaque;
    state->count += 1;
    if (!same_text(info->name, player_name) && !same_text(info->name, inventory_name))
        state->bad = 1;
    if (info->size == 0 || info->size > 16)
        state->bad = 1;
    return !state->stop;
}

void read_entry(void) {
    u64 user = open_user();
    u64 provider = open_provider(user);
    u64 container = 0, update = 0, closed_use;
    const char *names[2] = { player_name, inventory_name };
    const char *one_name[1] = { player_name };
    u32 count = 2;
    XGameSaveBlob *blobs = (XGameSaveBlob *)blob_buffer;
    struct enumeration containers = {0,0,0}, blobs_seen = {0,0,0}, stopped = {0,0,1};

    CHECK(XGameSaveCreateContainer(provider, bad_name, &closed_use) == E_GS_INVALID_CONTAINER_NAME, 50);
    CHECK(XGameSaveGetRemainingQuota(0xdeadbeef, &closed_use) == E_GS_HANDLE_EXPIRED, 51);
    CHECK(XGameSaveCreateContainer(provider, slot_name, &container) == 0 && container != 0, 52);
    CHECK(XGameSaveReadBlobData(container, names, &count, sizeof(small_buffer), small_buffer) == E_GS_PROVIDED_BUFFER_TOO_SMALL, 53);

    count = 2;
    CHECK(XGameSaveReadBlobData(container, names, &count, sizeof(blob_buffer), blob_buffer) == 0 && count == 2, 54);
    CHECK(same_text(blobs[0].info.name, player_name) && blobs[0].info.size == sizeof(player_bytes), 55);
    CHECK(same_bytes(blobs[0].data, player_bytes, sizeof(player_bytes)), 56);
    CHECK(same_text(blobs[1].info.name, inventory_name) && blobs[1].info.size == sizeof(inventory_bytes), 57);
    CHECK(same_bytes(blobs[1].data, inventory_bytes, sizeof(inventory_bytes)), 58);

    CHECK(XGameSaveEnumerateContainerInfo(provider, &containers, container_callback) == 0, 59);
    CHECK(containers.count >= 1 && containers.bad == 0, 60);
    CHECK(XGameSaveEnumerateBlobInfo(container, &blobs_seen, blob_callback) == 0, 61);
    CHECK(blobs_seen.count == 2 && blobs_seen.bad == 0, 62);
    CHECK(XGameSaveEnumerateBlobInfo(container, &stopped, blob_callback) == 0 && stopped.count == 1, 63);
    struct enumeration container_prefix = {0,0,0}, container_exact = {0,0,0}, blob_prefix = {0,0,0};
    CHECK(XGameSaveEnumerateContainerInfoByName(provider, slot_prefix, &container_prefix, container_callback) == 0, 64);
    CHECK(container_prefix.count >= 1 && container_prefix.bad == 0, 65);
    CHECK(XGameSaveGetContainerInfo(provider, slot_name, &container_exact, container_callback) == 0, 66);
    CHECK(container_exact.count == 1 && container_exact.bad == 0, 67);
    CHECK(XGameSaveEnumerateBlobInfoByName(container, player_prefix, &blob_prefix, blob_callback) == 0, 68);
    CHECK(blob_prefix.count == 1 && blob_prefix.bad == 0, 69);

    // A mixed update that fails at submit time is atomic: neither its new
    // blob nor its metadata/actions replace the prior snapshot.
    const char *changed_only[1] = { changed_name };
    CHECK(XGameSaveCreateUpdate(container, display_name, &update) == 0, 70);
    CHECK(XGameSaveSubmitBlobWrite(update, changed_name, inventory_bytes, sizeof(inventory_bytes)) == 0, 71);
    CHECK(XGameSaveSubmitBlobDelete(update, absent_name) == 0, 72);
    CHECK(XGameSaveSubmitUpdate(update) == E_GS_BLOB_NOT_FOUND, 73);
    count = 1;
    CHECK(XGameSaveReadBlobData(container, changed_only, &count, sizeof(blob_buffer), blob_buffer) == E_GS_BLOB_NOT_FOUND, 74);

    // A duplicate write action is rejected; closing without submit leaves the
    // previously committed player blob intact.
    CHECK(XGameSaveCreateUpdate(container, display_name, &update) == 0, 70);
    CHECK(XGameSaveSubmitBlobWrite(update, player_name, player_bytes, sizeof(player_bytes)) == 0, 75);
    CHECK(XGameSaveSubmitBlobWrite(update, player_name, inventory_bytes, sizeof(inventory_bytes)) != 0, 76);
    XGameSaveCloseUpdate(update);
    count = 1;
    CHECK(XGameSaveReadBlobData(container, one_name, &count, sizeof(blob_buffer), blob_buffer) == 0, 77);
    CHECK(same_bytes(((XGameSaveBlob *)blob_buffer)->data, player_bytes, sizeof(player_bytes)), 78);

    u64 obsolete = 0;
    CHECK(XGameSaveCreateContainer(provider, obsolete_name, &obsolete) == 0, 79);
    CHECK(XGameSaveCreateUpdate(obsolete, display_name, &update) == 0, 79);
    CHECK(XGameSaveSubmitUpdate(update) == 0, 79);
    XGameSaveCloseContainer(obsolete);
    CHECK(XGameSaveDeleteContainer(provider, obsolete_name) == 0, 79);

    CHECK(XGameSaveCreateUpdate(container, display_name, &update) == 0, 80);
    CHECK(XGameSaveSubmitBlobDelete(update, inventory_name) == 0, 81);
    CHECK(XGameSaveSubmitUpdate(update) == 0, 82);
    count = 1;
    CHECK(XGameSaveReadBlobData(container, &names[1], &count, sizeof(blob_buffer), blob_buffer) == E_GS_BLOB_NOT_FOUND, 83);
    XGameSaveCloseContainer(container);
    struct enumeration expired = {0,0,0};
    CHECK(XGameSaveEnumerateBlobInfo(container, &expired, blob_callback) == E_GS_HANDLE_EXPIRED, 84);
    XGameSaveCloseProvider(provider);
    XUserCloseHandle(user);
    XGameRuntimeUninitialize();
    ExitProcess(0);
}

void async_entry(void) {
    u64 user = open_user();
    u64 provider = 0, container = 0, update = 0, remaining = 0;
    const char *one_name[1] = { player_name };
    u32 out_count = 0;
    XGameSaveBlob *blobs = (XGameSaveBlob *)blob_buffer;

    CHECK(XGameRuntimeInitialize() == 0, 90);
    CHECK(XGameSaveInitializeProviderAsync(user, config, 0, &provider_block) == 0, 91);
    CHECK(XGameSaveInitializeProviderResult(&provider_block, &provider) == 0 && provider != 0, 92);
    CHECK(XGameSaveCreateContainer(provider, async_slot_name, &container) == 0 && container != 0, 93);
    CHECK(XGameSaveCreateUpdate(container, display_name, &update) == 0 && update != 0, 94);
    CHECK(XGameSaveSubmitBlobWrite(update, player_name, player_bytes, sizeof(player_bytes)) == 0, 95);
    CHECK(XGameSaveSubmitUpdateAsync(update, &submit_block) == 0, 96);
    CHECK(XGameSaveSubmitUpdateResult(&submit_block) == 0, 97);
    CHECK(XGameSaveGetRemainingQuotaAsync(provider, &quota_block) == 0, 98);
    CHECK(XGameSaveGetRemainingQuotaResult(&quota_block, &remaining) == 0 && remaining != 0, 99);
    CHECK(XGameSaveReadBlobDataAsync(container, one_name, 1, &read_block) == 0, 100);
    CHECK(XGameSaveReadBlobDataResult(&read_block, sizeof(blob_buffer), blob_buffer, &out_count) == 0 && out_count == 1, 101);
    CHECK(same_text(blobs[0].info.name, player_name) && blobs[0].info.size == sizeof(player_bytes), 102);
    CHECK(same_bytes(blobs[0].data, player_bytes, sizeof(player_bytes)), 103);
    XGameSaveCloseContainer(container);
    CHECK(XGameSaveDeleteContainerAsync(provider, async_slot_name, &delete_block) == 0, 104);
    CHECK(XGameSaveDeleteContainerResult(&delete_block) == 0, 105);
    XGameSaveCloseProvider(provider);
    XUserCloseHandle(user);
    XGameRuntimeUninitialize();
    ExitProcess(0);
}

#if !XENORA_SAVE_HANDLE_WITNESS
static XAsyncBlock bad_queue = {.queue = 0xdeadbeef};
static XAsyncBlock bad_callback = {.callback = 1};
static XAsyncBlock nonexec_callback = {.callback = (u64)player_bytes};

void reject_async_entry(void) {
    u64 user = open_user();
    u64 provider = open_provider(user);
    u64 container = 0, update = 0;
    XAsyncBlock *const malformed[] = {0, &bad_queue, &bad_callback, &nonexec_callback};
    const char *const after_rejection[] = {"after-null", "after-queue", "after-address", "after-data"};
    CHECK(XGameSaveCreateContainer(provider, slot_name, &container) == 0 && container != 0, 120);
    CHECK(XGameSaveCreateUpdate(container, "Uncommitted changes", &update) == 0 && update != 0, 121);
    CHECK(XGameSaveSubmitBlobWrite(update, player_name, inventory_bytes, sizeof(inventory_bytes)) == 0, 122);
    CHECK(XGameSaveSubmitBlobDelete(update, inventory_name) == 0, 123);

    for (u32 i = 0; i < sizeof(malformed) / sizeof(malformed[0]); ++i) {
        u32 rejected = XGameSaveSubmitUpdateAsync(update, malformed[i]);
        // Check the handle before checking the HRESULT: rejecting start must
        // leave its existing staged actions owned by this live update.
        CHECK(XGameSaveSubmitBlobWrite(update, after_rejection[i], player_bytes, sizeof(player_bytes)) == 0, 124 + i);
        CHECK(rejected == E_INVALIDARG, 128 + i);
    }
    XGameSaveCloseUpdate(update);
    XGameSaveCloseContainer(container);

    for (u32 i = 0; i < sizeof(malformed) / sizeof(malformed[0]); ++i) {
        CHECK(XGameSaveDeleteContainerAsync(provider, slot_name, malformed[i]) == E_INVALIDARG, 132 + i);
        CHECK(XGameSaveInitializeProviderAsync(user, config, 0, malformed[i]) == E_INVALIDARG, 136 + i);
        if (malformed[i] != 0) {
            u64 unexpected_provider = 0;
            CHECK(XGameSaveInitializeProviderResult(malformed[i], &unexpected_provider) == E_INVALIDARG &&
                  unexpected_provider == 0, 140 + i);
        }
    }

    XGameSaveCloseProvider(provider);
    XUserCloseHandle(user);
    XGameRuntimeUninitialize();
    ExitProcess(0);
}

void profile_entry(void) {
    u64 user = 0, id = 0, local = 0, used = 0, small_used = 0;
    char gamertag[97];
    char small = '!';
    u32 written = 0;
    CHECK(XGameRuntimeInitialize() == 0, 108);
    u32 started = XUserAddAsync(1, &user_block);
    if (started != 0) {
        CHECK(started == E_INVALIDARG, 109);
        CHECK(XUserAddResult(&user_block, &user) == E_INVALIDARG && user == 0, 110);
        XGameRuntimeUninitialize();
        ExitProcess(10);
    }
    CHECK(XUserAddResult(&user_block, &user) == 0 && user != 0, 111);
    CHECK(XUserGetId(user, &id) == 0 && id != 0, 112);
    CHECK(XUserGetLocalId(user, &local) == 0 && local == 1, 113);
    CHECK(XUserGetGamertag(user, 0, sizeof(gamertag), gamertag, &used) == 0 &&
          used > 1 && used <= sizeof(gamertag) && gamertag[used - 1] == 0, 114);
    CHECK(XUserGetGamertag(user, 0, 1, &small, &small_used) == E_INSUFFICIENT_BUFFER &&
          small_used == used && small == '!', 115);
    u64 output = GetStdHandle((u32)-11);
    CHECK(WriteConsoleA(output, &id, sizeof(id), &written, 0) && written == sizeof(id), 116);
    CHECK(WriteConsoleA(output, gamertag, (u32)used, &written, 0) && written == used, 117);
    XUserCloseHandle(user);
    XGameRuntimeUninitialize();
    ExitProcess(0);
}

void missing_entry(void) {
    u64 user = open_user();
    u64 provider = open_provider(user);
    u64 container = 0;
    const char *names[] = {player_name};
    u32 count = 1;
    CHECK(XGameSaveCreateContainer(provider, slot_name, &container) == 0 && container != 0, 118);
    CHECK(XGameSaveReadBlobData(container, names, &count, sizeof(blob_buffer), blob_buffer) ==
          E_FILE_NOT_FOUND, 119);
    XGameSaveCloseContainer(container);
    XGameSaveCloseProvider(provider);
    XUserCloseHandle(user);
    XGameRuntimeUninitialize();
    ExitProcess(0);
}
#endif
