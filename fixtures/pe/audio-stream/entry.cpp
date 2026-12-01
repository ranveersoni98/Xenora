// SPDX-License-Identifier: GPL-3.0-or-later

// Original sustained render fixture using the public Win64 audio interfaces.
using U32 = unsigned int;
using U16 = unsigned short;
using U64 = unsigned long long;
using Byte = unsigned char;
using Result = int;
struct Guid { U32 a; U16 b, c; Byte d[8]; };
#pragma pack(push, 1)
struct Wave { U16 tag, channels; U32 rate, average; U16 align, bits, extra; };
struct Buffer {
    U32 flags, bytes;
    const short *pcm;
    U32 play_begin, play_length, loop_begin, loop_length, loops;
    void *context;
};
struct VoiceState { void *context; U32 queued; U64 samples; };
#pragma pack(pop)
static_assert(sizeof(Wave) == 18 && sizeof(Buffer) == 44 && sizeof(VoiceState) == 20);

struct Object { void **table; };
template <class Method>
static Method method(Object *object, U32 slot) {
    return reinterpret_cast<Method>(object->table[slot]);
}

extern "C" {
__declspec(dllimport) Result XAudio2Create(Object **, U32, U32);
__declspec(dllimport) Result CoInitializeEx(void *, U32);
__declspec(dllimport) void CoUninitialize();
__declspec(dllimport) Result CoCreateInstance(const Guid *, void *, U32, const Guid *, void **);
__declspec(dllimport) void *CreateEventA(void *, int, int, const char *);
__declspec(dllimport) int SetEvent(void *);
__declspec(dllimport) U32 WaitForSingleObject(void *, U32);
__declspec(dllimport) int CloseHandle(void *);
__declspec(dllimport) void Sleep(U32);
__declspec(dllimport) U32 GetCurrentThreadId();
__declspec(dllimport) __declspec(noreturn) void ExitProcess(U32);
}

#define CHECK(condition) do { if (!(condition)) ExitProcess(__LINE__); } while (0)

using CreateMaster = Result (*)(Object *, Object **, U32, U32, U32, const U16 *, void *, U32);
using CreateSource = Result (*)(Object *, Object **, const Wave *, U32, float, void *, void *, void *);
using SourceCommand = Result (*)(Object *, U32, U32);
using Submit = Result (*)(Object *, const Buffer *, void *);
using State = void (*)(Object *, VoiceState *, U32);
using Destroy = void (*)(Object *);
using Release = U32 (*)(Object *);
using Endpoint = Result (*)(Object *, U32, U32, Object **);
using Activate = Result (*)(Object *, const Guid *, U32, void *, Object **);
using Initialize = Result (*)(Object *, U32, U32, U64, U64, const Wave *, const Guid *);
using GetService = Result (*)(Object *, const Guid *, Object **);
using GetValue = Result (*)(Object *, U32 *);
using ClientCommand = Result (*)(Object *);
using GetBuffer = Result (*)(Object *, U32, Byte **);
using ReleaseBuffer = Result (*)(Object *, U32, U32);

static constexpr U32 frames = 480;
static constexpr U32 quanta = 24;
static const Wave stereo = {1, 2, 48000, 192000, 4, 16, 0};
static const Guid enumerator_class = {0xbcde0395, 0xe52f, 0x467c, {0x8e,0x3d,0xc4,0x57,0x92,0x91,0x69,0x2e}};
static const Guid enumerator_iid = {0xa95664d2, 0x9614, 0x4f35, {0xa7,0x46,0xde,0x8d,0xb6,0x36,0x17,0xe6}};
static const Guid client_iid = {0x1cb9ad4c, 0xdbfa, 0x4c32, {0xb1,0x78,0xc2,0xf5,0x68,0xa7,0x03,0xb2}};
static const Guid render_iid = {0xf294acfc, 0x3146, 0x4483, {0xa7,0xbf,0xad,0xdc,0xa7,0xc2,0x60,0xe2}};

static short audio[2][frames * 2];
static Object *source;
static void *finished;
static U32 main_thread;
static U32 submitted, completed, started, passes;

static void queue_next() {
    U32 index = submitted++;
    Buffer next = {0, frames * 4, audio[index & 1], 0, 0, 0, 0, 0,
                   reinterpret_cast<void *>(static_cast<U64>(index + 1))};
    CHECK(method<Submit>(source, 21)(source, &next, nullptr) == 0);
}

// The compiler emits the seven-slot IXAudio2VoiceCallback vtable.
class StreamCallback {
public:
    virtual void OnVoiceProcessingPassStart(U32 bytes) {
        CHECK(GetCurrentThreadId() != main_thread);
        CHECK(bytes <= frames * 4);
    }
    virtual void OnVoiceProcessingPassEnd() {
        CHECK(++passes == completed);
        CHECK(SetEvent(finished));
    }
    virtual void OnStreamEnd() { ExitProcess(__LINE__); }
    virtual void OnBufferStart(void *context) {
        CHECK(reinterpret_cast<U64>(context) == ++started);
    }
    virtual void OnBufferEnd(void *context) {
        CHECK(reinterpret_cast<U64>(context) == ++completed);
        CHECK(completed <= quanta);
        // Keep two reusable buffers in flight until all quanta are submitted.
        if (submitted < quanta) {
            queue_next();
        } else if (completed == quanta) {
            // A callback stop takes effect at the following processing pass;
            // this lets the final buffer end and pass end finish normally.
            CHECK(method<SourceCommand>(source, 20)(source, 0, 0) == 0);
        }
    }
    virtual void OnLoopEnd(void *) { ExitProcess(__LINE__); }
    virtual void OnVoiceError(void *, Result) { ExitProcess(__LINE__); }
};

static void put_packet(Object *render) {
    Byte *packet = nullptr;
    CHECK(method<GetBuffer>(render, 3)(render, frames, &packet) == 0);
    CHECK(packet != nullptr);
    auto *pcm = reinterpret_cast<short *>(packet);
    for (U32 frame = 0; frame < frames; ++frame) {
        pcm[frame * 2] = 4096;
        pcm[frame * 2 + 1] = 2048;
    }
    CHECK(method<ReleaseBuffer>(render, 4)(render, frames, 0) == 0);
}

extern "C" void entry() {
    main_thread = GetCurrentThreadId();
    finished = CreateEventA(nullptr, 0, 0, nullptr);
    CHECK(finished != nullptr);
    for (U32 frame = 0; frame < frames; ++frame) {
        audio[0][frame * 2] = 8192;
        audio[0][frame * 2 + 1] = -4096;
        audio[1][frame * 2] = -16384;
        audio[1][frame * 2 + 1] = 8192;
    }

    Object *engine = nullptr, *master = nullptr;
    StreamCallback callback;
    CHECK(XAudio2Create(&engine, 0, 1) == 0);
    CHECK(method<CreateMaster>(engine, 7)(engine, &master, 2, 48000, 0, nullptr, nullptr, 6) == 0);
    CHECK(method<CreateSource>(engine, 5)(engine, &source, &stereo, 0, 1.0f, &callback, nullptr, nullptr) == 0);
    queue_next();
    queue_next();

    Object *enumerator = nullptr, *device = nullptr, *client = nullptr, *render = nullptr;
    CHECK(CoInitializeEx(nullptr, 0) == 0);
    CHECK(CoCreateInstance(&enumerator_class, nullptr, 1, &enumerator_iid,
                           reinterpret_cast<void **>(&enumerator)) == 0);
    CHECK(method<Endpoint>(enumerator, 4)(enumerator, 0, 0, &device) == 0);
    CHECK(method<Activate>(device, 3)(device, &client_iid, 1, nullptr, &client) == 0);
    CHECK(method<Initialize>(client, 3)(client, 0, 0, 100000ULL * quanta, 0, &stereo, nullptr) == 0);
    CHECK(method<GetService>(client, 14)(client, &render_iid, &render) == 0);
    U32 capacity = 0;
    CHECK(method<GetValue>(client, 4)(client, &capacity) == 0 && capacity == frames * quanta);
    // Prebuffer the entire bounded WASAPI stream before starting either API.
    // A delayed host observer cannot miss a producer deadline between XAudio2
    // callbacks; the two XAudio2 buffers are still replenished by callbacks.
    for (U32 quantum = 0; quantum < quanta; ++quantum) put_packet(render);
    U32 padding = 0;
    CHECK(method<GetValue>(client, 6)(client, &padding) == 0 && padding == capacity);
    CHECK(method<ClientCommand>(client, 10)(client) == 0);
    CHECK(method<SourceCommand>(source, 19)(source, 0, 0) == 0);

    U32 last_passes = 0;
    U32 last_padding = capacity;
    U64 last_samples = 0;
    while (last_passes < quanta) {
        // Auto-reset event signals may coalesce if the host delays this
        // observer. The callbacks still validate every individual buffer and
        // pass, and the observer requires monotonic, bounded progress.
        CHECK(WaitForSingleObject(finished, 0xffffffffu) == 0);
        U32 observed_passes = passes;
        U32 observed_completed = completed;
        CHECK(observed_passes >= last_passes && observed_passes <= observed_completed && observed_completed <= quanta);
        CHECK(method<GetValue>(client, 6)(client, &padding) == 0 && padding <= last_padding);
        VoiceState state;
        method<State>(source, 25)(source, &state, 0);
        CHECK(state.samples >= last_samples && state.samples >= static_cast<U64>(observed_passes) * frames);
        CHECK(state.samples <= static_cast<U64>(quanta) * frames);
        last_samples = state.samples;
        last_padding = padding;
        last_passes = observed_passes;
    }
    // WASAPI can be ahead of XAudio2 if its Start is scheduled separately.
    // In every case the final prebuffered packet must drain.
    for (U32 waits = 0; padding != 0 && waits < 1000; ++waits) {
        Sleep(1);
        U32 previous = padding;
        CHECK(method<GetValue>(client, 6)(client, &padding) == 0 && padding <= previous);
    }
    CHECK(padding == 0);
    Sleep(1);
    VoiceState final_state;
    method<State>(source, 25)(source, &final_state, 0);
    CHECK(final_state.samples == static_cast<U64>(quanta) * frames && final_state.queued == 0);
    CHECK(completed == quanta && started == quanta && submitted == quanta && passes == quanta);
    CHECK(method<SourceCommand>(source, 20)(source, 0, 0) == 0);
    method<Destroy>(source, 18)(source);
    method<Destroy>(master, 18)(master);
    CHECK(method<Release>(engine, 2)(engine) == 0);
    CHECK(method<ClientCommand>(client, 11)(client) == 0);
    CHECK(method<Release>(render, 2)(render) == 0);
    CHECK(method<Release>(client, 2)(client) == 0);
    CHECK(method<Release>(device, 2)(device) == 0);
    CHECK(method<Release>(enumerator, 2)(enumerator) == 0);
    CoUninitialize();
    CHECK(CloseHandle(finished));
    ExitProcess(0);
}
