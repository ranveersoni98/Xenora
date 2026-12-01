// SPDX-License-Identifier: GPL-3.0-or-later

// Original AMD64 guest using the public XAudio2.9 vtable and packed records.
typedef unsigned int u32;
typedef unsigned short u16;
typedef unsigned long long u64;
typedef int hresult;

struct engine;
struct source;

#pragma pack(push, 1)
struct format {
    u16 tag, channels;
    u32 sample_rate, average_bytes;
    u16 align, bits, extra;
};
struct buffer {
    u32 flags, audio_bytes;
    const short *audio;
    u32 play_begin, play_length, loop_begin, loop_length, loop_count;
    void *context;
};
struct voice_state {
    void *context;
    u32 queued;
    u64 samples;
};
#pragma pack(pop)
_Static_assert(sizeof(struct format) == 18, "Win64 WAVEFORMATEX");
_Static_assert(sizeof(struct buffer) == 44, "Win64 XAUDIO2_BUFFER");
_Static_assert(sizeof(struct voice_state) == 20, "Win64 XAUDIO2_VOICE_STATE");

struct engine_vtable {
    void (*query_interface)(void);
    void (*add_ref)(void);
    u32 (*release)(struct engine *);
    void (*callback_registration[2])(void);
    hresult (*create_source)(struct engine *, struct source **, const struct format *,
                             u32, float, void *, void *, void *);
    void (*create_submix)(void);
    hresult (*create_mastering)(struct engine *, void **, u32, u32, u32,
                                const u16 *, void *, u32);
    hresult (*start)(struct engine *);
    void (*stop)(struct engine *);
    hresult (*commit_changes)(struct engine *, u32);
};

struct source_vtable {
    void (*common_voice_methods_before_volume[12])(void);
    hresult (*set_volume)(struct source *, float, u32);
    void (*common_voice_methods_after_volume[5])(void);
    void (*destroy)(struct source *);
    hresult (*start)(struct source *, u32, u32);
    hresult (*stop)(struct source *, u32, u32);
    hresult (*submit)(struct source *, const struct buffer *, void *);
    hresult (*flush)(struct source *);
    void (*discontinuity)(void);
    void (*exit_loop)(void);
    void (*get_state)(struct source *, struct voice_state *, u32);
    hresult (*set_ratio)(struct source *, float, u32);
};
struct engine { const struct engine_vtable *v; };
struct source { const struct source_vtable *v; };

__declspec(dllimport) hresult XAudio2Create(struct engine **, u32, u32);
__declspec(dllimport) __declspec(noreturn) void ExitProcess(u32);
__declspec(dllimport) void Sleep(u32);
__declspec(dllimport) u32 GetCurrentThreadId(void);
__declspec(dllimport) void *CreateEventA(void *, int, int, const char *);
__declspec(dllimport) int SetEvent(void *);
__declspec(dllimport) u32 WaitForSingleObject(void *, u32);
__declspec(dllimport) int CloseHandle(void *);
#if defined(XENORA_ERROR_CASE)
__declspec(dllimport) void *VirtualAlloc(void *, u64, u32, u32);
__declspec(dllimport) int VirtualFree(void *, u64, u32);
#endif

#define CHECK(condition) do { if (!(condition)) ExitProcess(__LINE__); } while (0)

struct callback;
struct callback_vtable {
    void (*pass_start)(struct callback *, u32);
    void (*pass_end)(struct callback *);
    void (*stream_end)(struct callback *);
    void (*buffer_start)(struct callback *, void *);
    void (*buffer_end)(struct callback *, void *);
    void (*loop_end)(struct callback *, void *);
    void (*voice_error)(struct callback *, void *, hresult);
};
struct callback { const struct callback_vtable *v; };
static struct callback callback;
static struct source *source;
static struct engine *engine;
static u32 count;
static u32 events[32];
static u64 values[32];
static const struct format stereo = {1, 2, 48000, 192000, 4, 16, 0};
// Both buffers start as zero. OnBufferStart writes their actual samples.
static short pcm[8];
static short tail_pcm[4];
static const struct buffer looped = {
    .audio_bytes = sizeof pcm, .audio = pcm,
    .loop_begin = 1, .loop_length = 2, .loop_count = 1,
    .context = (void *)0x1122334455667788ULL
};
static const struct buffer tail = {
    .flags = 0x40, .audio_bytes = sizeof tail_pcm, .audio = tail_pcm,
    .context = (void *)0x9988776655443322ULL
};
static const struct buffer queued = {
    .audio_bytes = sizeof pcm, .audio = pcm,
    .context = (void *)0x123456789abcdef0ULL
};
static u32 supply;
static u32 main_thread;
static void *pass_finished;
#if defined(XENORA_OPERATION_TIMING)
static void *control_ready;
static void *control_applied;
#endif
#if defined(XENORA_ERROR_CASE)
static u32 expected_error;
static const u64 error_context = 0xfedcba9876543210ULL;
#endif
static void record(struct callback *self, u32 event, u64 value) {
    CHECK(self == &callback);
    CHECK(count < 32);
    events[count] = event;
    values[count++] = value;
}
static void pass_start(struct callback *self, u32 bytes) {
    CHECK(GetCurrentThreadId() != main_thread);
    record(self, 0, bytes);
    if (supply) {
        struct voice_state state;
        struct source *forbidden = 0;
        // Creating or destroying a voice on its active callback thread is
        // refused without invalidating the playing voice.
        CHECK(engine->v->create_source(engine, &forbidden, &stereo, 0, 2.0f, 0, 0, 0) == (hresult)0x88960001);
        CHECK(forbidden == 0);
        source->v->destroy(source);
        supply = 0;
        source->v->get_state(source, &state, 0);
        CHECK(state.queued == 0 && state.samples == 0);
        CHECK(source->v->submit(source, &looped, 0) == 0);
    }
}
static void pass_end(struct callback *self) {
    record(self, 1, 0);
    if (pass_finished) {
        CHECK(source->v->stop(source, 0, 0) == 0);
        CHECK(SetEvent(pass_finished));
    }
}
static void stream_end(struct callback *self) { record(self, 2, 0); }
static void buffer_start(struct callback *self, void *context) {
    record(self, 3, (u64)context);
    if (context == looped.context) {
#if defined(XENORA_OPERATION_TIMING)
        CHECK(source->v->set_volume(source, 0.5f, 0) == 0);
        // This synthetic barrier deliberately interleaves the ordinary guest
        // thread before the callback returns, so its operation-set timing is
        // observable in the output samples of this same quantum.
        CHECK(SetEvent(control_ready));
        CHECK(WaitForSingleObject(control_applied, 0xffffffffu) == 0);
#endif
        pcm[0] = 1000; pcm[1] = -1000;
        pcm[2] = 2000; pcm[3] = -2000;
        pcm[4] = 3000; pcm[5] = -3000;
        pcm[6] = 4000; pcm[7] = -4000;
    } else if (context == tail.context) {
#if defined(XENORA_OPERATION_TIMING)
        CHECK(source->v->set_volume(source, 1.0f, 0) == 0);
#endif
        tail_pcm[0] = 5000; tail_pcm[1] = -5000;
        tail_pcm[2] = 6000; tail_pcm[3] = -6000;
    }
}
static void buffer_end(struct callback *self, void *context) {
    record(self, 4, (u64)context);
    if (context == looped.context) CHECK(source->v->submit(source, &tail, 0) == 0);
}
static void loop_end(struct callback *self, void *context) { record(self, 5, (u64)context); }
static void voice_error(struct callback *self, void *context, hresult error) {
#if defined(XENORA_ERROR_CASE)
    CHECK(expected_error == 1);
    CHECK((u64)context == error_context && error == (hresult)0x80004003);
    expected_error = 0;
    record(self, 6, (u64)context);
#else
    (void)self; (void)context; (void)error;
    ExitProcess(__LINE__);
#endif
}
static const struct callback_vtable callbacks = {
    pass_start, pass_end, stream_end, buffer_start, buffer_end, loop_end, voice_error
};
static void expect(u32 at, u32 event, u64 value) {
    CHECK(events[at] == event && values[at] == value);
}
#if defined(XENORA_NATIVE_TIMING)
#define RENDER_WAIT_MS 100
#else
#define RENDER_WAIT_MS 11
#endif
void entry(void) {
    void *mastering = 0;
    struct voice_state state;
    main_thread = GetCurrentThreadId();
    pass_finished = CreateEventA(0, 0, 0, 0);
    CHECK(pass_finished != 0);
#if defined(XENORA_OPERATION_TIMING)
    control_ready = CreateEventA(0, 0, 0, 0);
    control_applied = CreateEventA(0, 0, 0, 0);
    CHECK(control_ready != 0 && control_applied != 0);
#endif
    CHECK(XAudio2Create(&engine, 0, 1) == 0);
    CHECK(engine->v->create_mastering(engine, &mastering, 2, 48000, 0, 0, 0, 6) == 0);
    CHECK(engine->v->create_source(engine, &source, &stereo, 0, 2.0f, (void *)1, 0, 0) == (hresult)0x80004003);
    CHECK(source == 0);
    callback.v = &callbacks;
    CHECK(engine->v->create_source(engine, &source, &stereo, 0, 2.0f, &callback, 0, 0) == 0);
    supply = 1;
    CHECK(source->v->start(source, 0, 0) == 0);
    // GetState is a pure read in scheduled startup and must not drive audio.
    source->v->get_state(source, &state, 0);
#if !defined(XENORA_NATIVE_TIMING)
    CHECK(count == 0);
#endif
    // The audio deadline must wake a guest waiting indefinitely for its
    // callback, even when there are no other runnable guest threads.
#if defined(XENORA_OPERATION_TIMING)
    CHECK(WaitForSingleObject(control_ready, 0xffffffffu) == 0);
    CHECK(source->v->set_volume(source, 0.25f, 0) == 0);
    CHECK(source->v->set_volume(source, 0.125f, 7) == 0);
    CHECK(engine->v->commit_changes(engine, 7) == 0);
    CHECK(SetEvent(control_applied));
#endif
    CHECK(WaitForSingleObject(pass_finished, 0xffffffffu) == 0);
#if defined(XENORA_OPERATION_TIMING)
    CHECK(CloseHandle(control_ready));
    CHECK(CloseHandle(control_applied));
#endif
    CHECK(CloseHandle(pass_finished));
    pass_finished = 0;
    CHECK(count == 8);
    source->v->get_state(source, &state, 0);
    CHECK(state.queued == 0 && state.samples == 0 && count == 8);
    expect(0, 0, 1920);
    expect(1, 3, (u64)looped.context);
    expect(2, 5, (u64)looped.context);
    expect(3, 4, (u64)looped.context);
    expect(4, 3, (u64)tail.context);
    expect(5, 4, (u64)tail.context);
    expect(6, 2, 0);
    expect(7, 1, 0);
    CHECK(source->v->stop(source, 0, 0) == 0);
    // Stop issued during a processing callback takes effect at the next
    // pass, before the stopped voice can flush every queued buffer.
    Sleep(RENDER_WAIT_MS);
    CHECK(source->v->submit(source, &queued, 0) == 0);
    CHECK(source->v->flush(source) == 0);
    CHECK(count == 9);
    expect(8, 4, (u64)queued.context);
    source->v->get_state(source, &state, 0);
    CHECK(count == 9);
    // The registered object remains guest-owned: an unreadable replacement
    // vtable must never become a callback target.
    callback.v = 0;
    CHECK(source->v->submit(source, &queued, 0) == 0);
    CHECK(source->v->start(source, 0, 0) == 0);
    Sleep(RENDER_WAIT_MS);
    source->v->get_state(source, &state, 0);
    CHECK(state.queued == 0 && count == 9);
    callback.v = &callbacks;
    source->v->destroy(source);
    // A new generation in the voice slot does not inherit the callback.
    CHECK(engine->v->create_source(engine, &source, &stereo, 0, 2.0f, 0, 0, 0) == 0);
    CHECK(source->v->submit(source, &queued, 0) == 0);
    CHECK(source->v->start(source, 0, 0) == 0);
    Sleep(RENDER_WAIT_MS);
    source->v->get_state(source, &state, 0);
    CHECK(count == 9 && state.queued == 0);
    source->v->destroy(source);
#if defined(XENORA_ERROR_CASE)
    // Submitted guest bytes must remain readable until playback. Unmapping
    // them is reported through the voice-error callback and leaves the
    // faulty cursor untouched, while another source still advances.
    struct source *healthy = 0;
    CHECK(engine->v->create_source(engine, &source, &stereo, 0, 2.0f, &callback, 0, 0) == 0);
    CHECK(engine->v->create_source(engine, &healthy, &stereo, 0, 2.0f, 0, 0, 0) == 0);
    void *memory = VirtualAlloc(0, 4096, 0x3000, 4);
    CHECK(memory != 0);
    struct buffer bad = {.audio_bytes = 16, .audio = memory, .context = (void *)error_context};
    CHECK(source->v->submit(source, &bad, 0) == 0);
    CHECK(VirtualFree(memory, 0, 0x8000));
    CHECK(healthy->v->submit(healthy, &queued, 0) == 0);
    expected_error = 1;
    CHECK(source->v->start(source, 0, 0) == 0);
    CHECK(healthy->v->start(healthy, 0, 0) == 0);
    Sleep(RENDER_WAIT_MS);
    CHECK(expected_error == 0 && count == 13);
    expect(9, 0, 1904);
    expect(10, 3, error_context);
    expect(11, 6, error_context);
    expect(12, 1, 0);
    source->v->get_state(source, &state, 0);
    CHECK(state.queued == 1 && state.samples == 0);
    healthy->v->get_state(healthy, &state, 0);
    CHECK(state.queued == 0 && state.samples == 4);
    CHECK(source->v->flush(source) == 0);
    CHECK(count == 14);
    expect(13, 4, error_context);
    source->v->destroy(source);
    healthy->v->destroy(healthy);
    u32 final_count = 14;
#else
    u32 final_count = 9;
#endif
    CHECK(engine->v->release(engine) == 0);
    CHECK(count == final_count);
    // Leave time for the optional native device to consume the final quantum.
    Sleep(200);
    CHECK(count == final_count);
    ExitProcess(0);
}
