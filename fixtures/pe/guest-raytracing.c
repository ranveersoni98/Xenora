// SPDX-License-Identifier: GPL-3.0-or-later
//
// Original freestanding witness of Xenora's synthetic ray tracing ABI.
// Two indexed meshes, three instances, primary and shadow rays across two
// scenes. Records and RGBA8 pixels remain available in the .rt section
// for an independent host test. No Windows SDK or C runtime is linked.
typedef unsigned char u8;
typedef unsigned short u16;
typedef unsigned int u32;
typedef unsigned long long u64;

int _fltused = 0;
#define IMPORT __declspec(dllimport)
#define S_OK 0u
#define INVALID 0x80070057u
#define LIFETIME 0x80070005u
#define COUNT 8u

struct BlasDesc {
    const void *vertices;
    const void *indices;
    u32 vertex_count, vertex_stride, index_count, index_size, flags, reserved;
};
struct Instance {
    float transform[3][4];
    u32 structure_index, mask, flags, reserved;
};
struct Ray {
    float origin[3], t_min, direction[3], t_max;
    u32 mask, reserved[3];
};
struct Hit {
    u32 hit;
    float distance;
    u32 primitive, instance;
    float barycentric[2];
    u32 reserved[2];
};
_Static_assert(sizeof(struct BlasDesc) == 40, "BLAS layout");
_Static_assert(sizeof(struct Instance) == 64, "instance layout");
_Static_assert(sizeof(struct Ray) == 48, "ray layout");
_Static_assert(sizeof(struct Hit) == 32, "hit layout");

IMPORT void __declspec(noreturn) ExitProcess(u32 status);
IMPORT u32 XenoraRaytracingQuerySupport(u32 *out);
IMPORT u32 XenoraCreateBlas(const struct BlasDesc *desc, u64 *out);
IMPORT u32 XenoraCreateTlas(const u64 *blas, u32 blas_count, const struct Instance *instances, u32 instance_count, u64 *out);
IMPORT u32 XenoraUpdateTlasInstances(u64 tlas, const u64 *blas, u32 blas_count, const struct Instance *instances, u32 instance_count);
IMPORT u32 XenoraTraceRays(u64 tlas, const struct Ray *rays, u32 count, u32 flags, struct Hit *hits);
IMPORT u32 XenoraDestroyAccelerationStructure(u64 handle);

static const float ground[4][3] = {
    {-8,-8,0}, {8,-8,0}, {8,8,0}, {-8,8,0}
};
static const u16 ground_indices[6] = {0,1,2, 0,2,3};
// A closed box, with the top triangles first, then bottom and sides.
static const float solid[8][4] = {
    {-1,-1,0,9}, {1,-1,0,9}, {1,1,0,9}, {-1,1,0,9},
    {-1,-1,2,9}, {1,-1,2,9}, {1,1,2,9}, {-1,1,2,9}
};
static const u32 solid_indices[36] = {
    4,5,6, 4,6,7, 0,2,1, 0,3,2,
    0,1,5, 0,5,4, 1,2,6, 1,6,5,
    2,3,7, 2,7,6, 3,0,4, 3,4,7
};
static struct Instance instances[3] = {
    {{{1,0,0,0},{0,1,0,0},{0,0,1,0}}, 0,1,0,0},
    {{{1,0,0,0},{0,1,0,0},{0,0,1,2}}, 1,2,1,0},
    {{{0,-0.5f,0,4},{0.5f,0,0,0},{0,0,0.5f,1}}, 1,4,0,0}
};
static struct Ray primary[COUNT] = {
    {{0.5f,-0.25f,8},0,{0,0,-1},16,7,{0,0,0}},
    {{-2.5f,-0.25f,8},0,{0,0,-1},16,7,{0,0,0}},
    {{4.125f,0.25f,8},0,{0,0,-1},16,7,{0,0,0}},
    {{10,0.25f,8},0,{0,0,-1},16,7,{0,0,0}},
    {{0.5f,-0.25f,8},0,{0,0,-1},16,1,{0,0,0}},
    {{4.125f,0.25f,8},0,{0,0,-1},16,1,{0,0,0}},
    {{-0.25f,0.5f,8},0,{0,0,-1},16,2,{0,0,0}},
    {{-0.25f,0.5f,8},0,{0,0,-1},16,0,{0,0,0}}
};
static struct Ray shadow[COUNT];
struct Report {
    u32 magic, completed, supported, reserved;
    struct Hit primary[2][COUNT];
    struct Hit shadow[2][COUNT];
    struct Hit opaque[COUNT];
    u8 pixels[2][COUNT][4];
};
#pragma section(".rt", read, write)
__declspec(allocate(".rt")) static struct Report report;
static u64 blas[2], tlas, stale;
static struct Hit untouched;

static void require(u32 actual, u32 expected, u32 status) {
    if (actual != expected) ExitProcess(status);
}

static void render(u32 frame) {
    require(XenoraTraceRays(tlas, primary, COUNT, 0, report.primary[frame]), S_OK, 20 + frame);
    for (u32 i=0; i<COUNT; ++i) {
        const struct Hit *hit = &report.primary[frame][i];
        shadow[i].origin[0] = primary[i].origin[0];
        shadow[i].origin[1] = primary[i].origin[1];
        shadow[i].origin[2] = 8.125f - hit->distance;
        shadow[i].direction[2] = 1;
        shadow[i].t_max = 16;
        shadow[i].mask = hit->hit ? 6 : 0;
    }
    require(XenoraTraceRays(tlas, shadow, COUNT, 0, report.shadow[frame]), S_OK, 22 + frame);
    for (u32 i=0; i<COUNT; ++i) {
        const struct Hit *hit = &report.primary[frame][i];
        u8 *pixel = report.pixels[frame][i];
        // Encoded material colours, with a discrete visibility attenuation.
        const u8 bright = report.shadow[frame][i].hit ? 64 : 192;
        pixel[0] = hit->hit && hit->instance == 0 ? bright : 0;
        pixel[1] = hit->hit && hit->instance == 1 ? bright : 0;
        pixel[2] = hit->hit && hit->instance == 2 ? bright : 0;
        pixel[3] = 255;
    }
}

void entry(void) {
    struct BlasDesc ground_desc = {ground, ground_indices, 4,12,6,2,1,0};
    struct BlasDesc solid_desc = {solid, solid_indices, 8,16,36,4,0,0};
    report.magic = 0x52545931u;
    require(XenoraRaytracingQuerySupport(&report.supported), S_OK, 1);
    if (report.supported != 1) ExitProcess(2);
    // Refused creations cannot publish a handle.
    stale = 0x12345678u;
    ground_desc.index_count = 0;
    require(XenoraCreateBlas(&ground_desc, &stale), INVALID, 60);
    ground_desc.index_count = 6;
    ground_desc.vertex_stride = 10;
    require(XenoraCreateBlas(&ground_desc, &stale), INVALID, 61);
    ground_desc.vertex_stride = 12;
    static const u16 invalid_indices[6] = {0,1,4, 0,2,3};
    ground_desc.indices = invalid_indices;
    require(XenoraCreateBlas(&ground_desc, &stale), INVALID, 62);
    ground_desc.indices = ground_indices;
    require(XenoraCreateBlas(&ground_desc, (u64 *)~(u64)7), INVALID, 63);
    if (stale != 0x12345678u) ExitProcess(64);

    require(XenoraCreateBlas(&ground_desc, &blas[0]), S_OK, 3);
    require(XenoraCreateBlas(&solid_desc, &blas[1]), S_OK, 4);
    require(XenoraCreateTlas(blas, 2, instances, 3, &tlas), S_OK, 5);
    require(XenoraDestroyAccelerationStructure(blas[0]), LIFETIME, 6);
    require(XenoraTraceRays(tlas, primary, COUNT, 4, report.opaque), S_OK, 7);
    render(0);

    // A rejected singular transform leaves the existing scene and output valid.
    instances[1].transform[0][0] = 0;
    require(XenoraUpdateTlasInstances(tlas, blas, 2, instances, 3), INVALID, 30);
    require(XenoraTraceRays(tlas, primary, 1, 0, &untouched), S_OK, 31);
    if (untouched.hit != 1 || untouched.instance != 1) ExitProcess(32);
    instances[1].transform[0][0] = 1;
    instances[1].transform[0][3] = -3;
    require(XenoraUpdateTlasInstances(tlas, blas, 2, instances, 3), S_OK, 33);
    render(1);

    // Invalid intervals, non-finite values, invalid pointers, oversized ranges
    // and stale/wrong-type handles are refused instead of faulting the host.
    untouched.hit = 0x12345678u;
    primary[0].t_min = 17;
    require(XenoraTraceRays(tlas, primary, 1, 0, &untouched), INVALID, 40);
    primary[0].t_min = 0;
    union { u32 bits; float value; } nan = {0x7fc00000};
    primary[0].direction[0] = nan.value;
    require(XenoraTraceRays(tlas, primary, 1, 0, &untouched), INVALID, 41);
    primary[0].direction[0] = 0;
    require(XenoraTraceRays(tlas, primary, 65537, 0, &untouched), INVALID, 42);
    require(XenoraTraceRays(tlas, primary, 1, 0, (struct Hit *)~(u64)3), INVALID, 43);
    require(XenoraTraceRays(blas[0], primary, 1, 0, &untouched), INVALID, 44);
    require(XenoraTraceRays(tlas, primary, 1, 8, &untouched), INVALID, 45);
    if (untouched.hit != 0x12345678u) ExitProcess(46);
    require(XenoraCreateBlas(&solid_desc, &stale), S_OK, 47);
    require(XenoraDestroyAccelerationStructure(stale), S_OK, 48);
    u64 missing[2] = {blas[0], stale};
    require(XenoraCreateTlas(missing, 2, instances, 3, &stale), INVALID, 49);
    if (stale != missing[1]) ExitProcess(65);
    require(XenoraDestroyAccelerationStructure(tlas), S_OK, 50);
    require(XenoraTraceRays(tlas, primary, 1, 0, &untouched), INVALID, 51);
    require(XenoraDestroyAccelerationStructure(tlas), INVALID, 52);
    require(XenoraDestroyAccelerationStructure(blas[0]), S_OK, 53);
    require(XenoraDestroyAccelerationStructure(blas[1]), S_OK, 54);
    report.completed = 2;
    ExitProcess(0);
}
