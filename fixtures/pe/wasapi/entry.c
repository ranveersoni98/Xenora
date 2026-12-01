// SPDX-License-Identifier: GPL-3.0-or-later

// Original program invoking public COM and WASAPI ABI through guest vtables.
typedef unsigned int UINT;
typedef unsigned short WORD;
typedef unsigned char BYTE;
typedef unsigned long long U64;
typedef int HRESULT;

typedef struct {
    UINT a;
    WORD b, c;
    BYTE d[8];
} GUID;

#pragma pack(push, 1)
typedef struct {
    WORD tag, channels;
    UINT rate, avg;
    WORD align, bits, extra;
} WAVEFORMATEX;
#pragma pack(pop)

typedef struct Object Object;
struct Object { void **vt; };

__declspec(dllimport) HRESULT CoInitializeEx(void *, UINT);
__declspec(dllimport) void CoUninitialize(void);
__declspec(dllimport) HRESULT CoCreateInstance(const GUID *, void *, UINT, const GUID *, void **);
__declspec(dllimport) void CoTaskMemFree(void *);
__declspec(dllimport) void ExitProcess(UINT);
__declspec(dllimport) void Sleep(UINT);

static const GUID clsid = {0xbcde0395, 0xe52f, 0x467c, {0x8e,0x3d,0xc4,0x57,0x92,0x91,0x69,0x2e}};
static const GUID enumerator_iid = {0xa95664d2, 0x9614, 0x4f35, {0xa7,0x46,0xde,0x8d,0xb6,0x36,0x17,0xe6}};
static const GUID client_iid = {0x1cb9ad4c, 0xdbfa, 0x4c32, {0xb1,0x78,0xc2,0xf5,0x68,0xa7,0x03,0xb2}};
static const GUID render_iid = {0xf294acfc, 0x3146, 0x4483, {0xa7,0xbf,0xad,0xdc,0xa7,0xc2,0x60,0xe2}};

typedef HRESULT (*DefaultEndpoint)(Object *, UINT, UINT, Object **);
typedef HRESULT (*Activate)(Object *, const GUID *, UINT, void *, Object **);
typedef HRESULT (*MixFormat)(Object *, WAVEFORMATEX **);
typedef HRESULT (*Initialize)(Object *, UINT, UINT, U64, U64, const WAVEFORMATEX *, const GUID *);
typedef HRESULT (*GetService)(Object *, const GUID *, Object **);
typedef HRESULT (*GetValue)(Object *, UINT *);
typedef HRESULT (*GetBuffer)(Object *, UINT, BYTE **);
typedef HRESULT (*ReleaseBuffer)(Object *, UINT, UINT);
typedef HRESULT (*Method)(Object *);
typedef UINT (*Release)(Object *);

#define CHECK(condition, code) do { if (!(condition)) ExitProcess(code); } while (0)
#define CALL(object, slot, type) ((type)((object)->vt[slot]))

void entry(void) {
    Object *enumerator = 0, *device = 0, *client = 0, *render = 0;
    WAVEFORMATEX *format = 0;
    BYTE *pcm = 0;
    UINT capacity = 0, padding = 0;
    CHECK(CoInitializeEx(0, 0) == 0, 1);
    CHECK(CoCreateInstance(&clsid, 0, 1, &enumerator_iid, (void **)&enumerator) == 0, 2);
    CHECK(CALL(enumerator, 4, DefaultEndpoint)(enumerator, 0, 0, &device) == 0, 3);
    CHECK(CALL(device, 3, Activate)(device, &client_iid, 1, 0, &client) == 0, 4);
    CHECK(CALL(client, 8, MixFormat)(client, &format) == 0, 5);
    CHECK(format->rate == 48000 && format->channels == 2 && format->align == 8 && format->bits == 32, 6);
    CHECK(CALL(client, 3, Initialize)(client, 0, 0, 100000, 0, format, 0) == 0, 7);
    CoTaskMemFree(format);
    CHECK(CALL(client, 4, GetValue)(client, &capacity) == 0 && capacity == 480, 8);
    CHECK(CALL(client, 14, GetService)(client, &render_iid, &render) == 0, 9);
    CHECK(CALL(render, 3, GetBuffer)(render, capacity, &pcm) == 0 && pcm, 10);
    // Float32 bit patterns, exactly representable nonzero stereo samples.
    UINT *words = (UINT *)pcm;
    for (UINT frame = 0; frame < capacity; ++frame) {
        words[frame * 2] = 0x3e800000;     // +0.25
        words[frame * 2 + 1] = 0xbe000000; // -0.125
    }
    CHECK(CALL(render, 4, ReleaseBuffer)(render, capacity, 0) == 0, 11);
    CHECK(CALL(client, 6, GetValue)(client, &padding) == 0 && padding == capacity, 12);
    CHECK(CALL(render, 3, GetBuffer)(render, 1, &pcm) == (HRESULT)0x88890006, 13);
    CHECK(CALL(client, 10, Method)(client) == 0, 14);
    Sleep(20);
    CHECK(CALL(client, 6, GetValue)(client, &padding) == 0 && padding == 0, 15);
    CHECK(CALL(client, 11, Method)(client) == 0, 16);
    CHECK(CALL(client, 12, Method)(client) == 0, 17);
    CHECK(CALL(render, 2, Release)(render) == 0, 18);
    CHECK(CALL(client, 2, Release)(client) == 0, 19);
    CHECK(CALL(device, 2, Release)(device) == 0, 20);
    CHECK(CALL(enumerator, 2, Release)(enumerator) == 0, 21);
    CoUninitialize();
    ExitProcess(0);
}
