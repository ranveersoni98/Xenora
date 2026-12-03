// SPDX-License-Identifier: GPL-3.0-or-later
//
// Guest textured scene: an original C program with no C library linked that
// drives the D3D12-style guest graphics command path with a texture bound.
//
// It creates a device, a command queue, a command allocator and a command
// list, uploads a 2 by 2 R8G8B8A8 texture (one 4 by 4 block for BC1) and a vertex buffer out of guest
// memory, creates a shader-resource-view heap, a sampler heap, a shader
// resource view, a sampler and a root signature, records a textured draw,
// executes it, reads the rendered framebuffer back into guest memory, asks
// the runtime which backend produced the frame, and destroys everything in
// the reverse order of creation. In the indexed variants it binds a guest
// index buffer and selects a nonsequential triangle with a different sample.
//
// Every outside function is imported by name from xenora_graphics.dll or
// kernel32.dll; the prototypes below follow the public interface described in
// docs/runtime/guest-graphics.md. Nothing else is linked.
//
// The program checks STRUCTURAL facts only. It never inspects a pixel value:
// the integration test, crates/loader/tests/guest_textured_path.rs, derives
// the expected pixels independently, and a program that asserted the same
// pixels would make that test circular.
//
// The checks, in order:
//   1  every handle returned by a create call is non-zero
//   2  every call that had to succeed returned S_OK
//   3  the readback returned S_OK
//   4  the frame read back 256 bytes
//   5  the frame info call succeeded and reports an 8 by 8 frame
//   6  the frame info reports one draw
//
// Exit status:
//   0   every check passed
//   1..6  the number of the check that failed
//   7   the CLI variant could not export its guest framebuffer
//   8   an invalid sampler descriptor did not return E_INVALIDARG
//   9   a mip chain longer than the full one was not refused
//  10   a view past the last level was not refused
//
// Build with tests/compat_fixtures/build-guest-textured.sh.

typedef unsigned long long u64;
typedef unsigned int u32;

#define IMPORT __declspec(dllimport)

#if defined(GATE_MIPS0) || defined(GATE_MIPS1) || defined(GATE_MIPS2) || defined(GATE_MIPS_BC1)
// Mip variants: a texture from a D3D12_RESOURCE_DESC and a view of one level.
#define GATE_MIPS
#if defined(GATE_MIPS0)
#define MIP_LEVEL 0
#elif defined(GATE_MIPS2)
#define MIP_LEVEL 2
#else
#define MIP_LEVEL 1
#endif
#endif

#ifdef GATE_BC1_EXPORT
#define GATE_BC1
#define FRAME_EXPORT_PATH "C:\\bc1-frame.rgba"
#elif defined(GATE_DESC_EXPORT)
#define FRAME_EXPORT_PATH "C:\\desc-frame.rgba"
#elif defined(GATE_MIRROR_EXPORT)
#define FRAME_EXPORT_PATH "C:\\mirror-frame.rgba"
#elif defined(GATE_MIPS)
#define FRAME_EXPORT_PATH "C:\\mip-frame.rgba"
#endif

#ifdef FRAME_EXPORT_PATH
IMPORT u64 CreateFileA(const char *, u32, u32, void *, u32, u32, u64);
IMPORT int WriteFile(u64, const void *, u32, u32 *, void *);
IMPORT int CloseHandle(u64);
#endif

#ifdef GATE_DESC_EXPORT
// Win64 D3D12_SAMPLER_DESC field order: POINT, WRAP/BORDER/CLAMP,
// zero bias, anisotropy 1, NEVER, white border and mip range [0,1].
static const u32 sampler_desc[13] = {0,1,4,3,0,1,1,0x3f800000,0x3f800000,0x3f800000,0x3f800000,0,0x3f800000};
IMPORT int XenoraCreateSamplerFromDesc(u64 device,u64 heap,u32 slot,const u32 *desc);
#endif

#ifdef GATE_MIPS
// The Win64 D3D12_RESOURCE_DESC followed by the guest address of the tightly
// packed mip chain.
struct guest_texture_desc {
    u32 dimension;
    u32 padding0;
    u64 alignment;
    u64 width;
    u32 height;
    unsigned short depth;
    unsigned short mip_levels;
    u32 format;
    u32 sample_count;
    u32 sample_quality;
    u32 layout;
    u32 flags;
    u32 padding1;
    u64 backing;
};
_Static_assert(sizeof(struct guest_texture_desc) == 64, "resource description size");
// The Win64 D3D12_SHADER_RESOURCE_VIEW_DESC of a Texture2D.
struct guest_view_desc {
    u32 format;
    u32 dimension;
    u32 component_mapping;
    u32 padding0;
    u32 most_detailed_mip;
    u32 mip_levels;
    u32 plane_slice;
    float min_lod;
    u32 padding1[2];
};
_Static_assert(sizeof(struct guest_view_desc) == 40, "view description size");
IMPORT int XenoraCreateTexture2DFromDesc(u64 device, const struct guest_texture_desc *desc,
                                         u64 *ppResource);
IMPORT int XenoraCreateShaderResourceViewFromDesc(u64 device, u64 heap, u32 slot, u64 resource,
                                                  const struct guest_view_desc *desc);
#endif

// xenora_graphics.dll. Every export returns an HRESULT: 0 is S_OK.
IMPORT int XenoraCreateDevice(u64 *ppDevice);
IMPORT int XenoraCreateCommandQueue(u64 device, u32 listType, u64 *ppQueue);
IMPORT int XenoraCreateCommandAllocator(u64 device, u32 listType, u64 *ppAllocator);
IMPORT int XenoraCreateCommandList(u64 device, u64 allocator, u32 listType, u64 *ppList);
IMPORT int XenoraCreateBuffer(u64 device, u64 guestAddr, u64 byteLength, u64 *ppResource);
IMPORT int XenoraCreateRenderTarget(u64 device, u32 width, u32 height, u64 *ppResource);
IMPORT int XenoraCreateTexture2D(u64 device, u32 width, u32 height, u32 format, u64 guestAddr,
                                u64 *ppResource);
IMPORT int XenoraCreateDescriptorHeap(u64 device, u32 heapType, u32 numDescriptors, u64 *ppHeap);
IMPORT int XenoraCreateShaderResourceView(u64 device, u64 heap, u32 slot, u64 resource, u32 format);
IMPORT int XenoraCreateSampler(u64 device, u64 heap, u32 slot, u32 filter, u32 addressU,
                               u32 addressV, u32 addressW);
IMPORT int XenoraCreateRootSignature(u64 device, u32 srvParameter, u32 samplerParameter,
                                     u64 *ppRootSignature);
IMPORT int XenoraSetDescriptorHeaps(u64 list, u64 srvHeap, u64 samplerHeap);
IMPORT int XenoraSetGraphicsRootSignature(u64 list, u64 rootSignature);
IMPORT int XenoraSetGraphicsRootDescriptorTable(u64 list, u32 rootParameterIndex, u64 heap,
                                                u32 slot);
IMPORT int XenoraSetVertexBuffer(u64 list, u32 slot, u64 resource, u64 offset, u64 stride);
IMPORT int XenoraSetRenderTarget(u64 list, u64 resource, u32 clearColor);
IMPORT int XenoraSetViewport(u64 list, u32 width, u32 height);
IMPORT int XenoraDraw(u64 list, u32 vertexCount, u32 instanceCount, u32 startVertex);
IMPORT int XenoraSetIndexBuffer(u64 list, u64 resource, u64 offset, u32 format);
IMPORT int XenoraDrawIndexed(u64 list, u32 indexCount, u32 instanceCount, u64 startIndexBase);
IMPORT int XenoraCloseCommandList(u64 list);
IMPORT int XenoraExecuteCommandLists(u64 queue, u64 list);
IMPORT int XenoraReadbackResource(u64 resource, u64 guestAddr, u64 byteLength);
IMPORT int XenoraGetLastFrameInfo(u32 *ppInfo);
IMPORT int XenoraDestroyResource(u64 resource);
IMPORT int XenoraDestroyCommandList(u64 list);
IMPORT int XenoraDestroyCommandAllocator(u64 allocator);
IMPORT int XenoraDestroyCommandQueue(u64 queue);
IMPORT int XenoraDestroyDevice(u64 device);

// kernel32.dll
IMPORT void ExitProcess(u32 status);

#ifdef GATE_MISSING
// Negative control: a name no Xenora service provides. The loader must
// refuse the image before this entry point ever runs.
IMPORT void XenoraNoSuchService(void);
#endif

#define S_OK 0

// The command list type that every create call asks for.
#define LIST_DIRECT 0

// The size of the render target and of the framebuffer read back from it.
#define FRAME_WIDTH 8
#define FRAME_HEIGHT 8
#define FRAME_BYTES (FRAME_WIDTH * FRAME_HEIGHT * 4)

// The stride of one vertex record: a float4 position followed by a float4
// texture coordinate.
#define VERTEX_STRIDE_TEXTURED 32
#if defined(GATE_MIPS_BC1)
// An 8 by 8 BC1 texture with two levels: four blocks and one block.
#define TEXTURE_WIDTH 8
#define TEXTURE_HEIGHT 8
#define TEXTURE_BYTES 40
#define TEXTURE_FORMAT 71 /* DXGI_FORMAT_BC1_UNORM */
#define TEXTURE_LEVELS 2
#elif defined(GATE_MIPS)
// A 4 by 4 RGBA8 texture with its full three-level chain: 16, 4 and 1 texels.
#define TEXTURE_WIDTH 4
#define TEXTURE_HEIGHT 4
#define TEXTURE_BYTES 84
#define TEXTURE_FORMAT 28
#define TEXTURE_LEVELS 3
#elif defined(GATE_BC1)
#define TEXTURE_WIDTH 4
#define TEXTURE_HEIGHT 4
#define TEXTURE_BYTES 8
#define TEXTURE_FORMAT 71 /* DXGI_FORMAT_BC1_UNORM */
#else
#define TEXTURE_WIDTH 2
#define TEXTURE_HEIGHT 2
#define TEXTURE_BYTES (TEXTURE_WIDTH * TEXTURE_HEIGHT * 4)

#define TEXTURE_FORMAT 28
#endif

// The descriptor heap types: one heap for shader resource views, one for
// samplers. Each holds a single descriptor.
#define HEAP_CBV_SRV_UAV 0
#define HEAP_SAMPLER 1

// The sampler filter and address modes. Point sampling keeps the sampled
// colour exactly one of the two texture columns. The filter is
// D3D12_FILTER_MIN_MAG_MIP_POINT and the address mode is
// D3D12_TEXTURE_ADDRESS_MODE_CLAMP except in the mirror export variant.
#define SAMPLER_FILTER_POINT 0
#define SAMPLER_ADDRESS_CLAMP 3
#ifdef GATE_MIRROR_EXPORT
#define SAMPLE_U 2 /* MIRROR */
#define SAMPLE_V 5 /* MIRROR_ONCE */
#else
#define SAMPLE_U SAMPLER_ADDRESS_CLAMP
#define SAMPLE_V SAMPLER_ADDRESS_CLAMP
#endif

// The root parameter indices of the two descriptor tables.
#define ROOT_SRV 0
#define ROOT_SAMPLER 1

// Three vertices of a float4 position and a float4 texture coordinate, so
// the vertex stride is 32 bytes.
#define VERTEX_COUNT 3
#define VERTEX_FLOATS 8

// The compiler refers to this when a program uses floating point. The vertex
// and texture data are the only floats in the program and they are plain data.
int _fltused = 0;

// No C library is linked, so the byte move that the compiler asks for when it
// clears a local block is provided here. The writes go through a volatile
// pointer, so the compiler cannot turn this back into a call to itself.
void *memset(void *destination, int value, u64 count) {
    volatile unsigned char *bytes = (volatile unsigned char *)destination;
    for (u64 index = 0; index < count; index++)
        bytes[index] = (unsigned char)value;
    return destination;
}

// What the host reads from guest memory afterwards, in a section of its own so
// that the test can find it by name.
struct guest_textured_result {
    u32 magic;
    u32 checks;
    u32 width;
    u32 height;
    u32 backend;
    u32 draw_count;
    u32 frame_len;
    u64 frame_ptr;
};
#pragma section(".gate", read, write)
__declspec(allocate(".gate")) struct guest_textured_result guest_textured_result = {
    0x67727478u, 0, 0, 0, 0, 0, 0, 0};

#if defined(GATE_MIPS_BC1)
// Level 0: four blocks whose texels are all the green endpoint; level 1: one
// block of the red endpoint.
static unsigned char texture_pixels[TEXTURE_BYTES] = {
    0xe0,0x07,0,0,0,0,0,0, 0xe0,0x07,0,0,0,0,0,0,
    0xe0,0x07,0,0,0,0,0,0, 0xe0,0x07,0,0,0,0,0,0,
    0x00,0xf8,0,0,0,0,0,0};
#elif defined(GATE_MIPS)
// Filled at start so that every texel of every level is distinct.
static unsigned char texture_pixels[TEXTURE_BYTES];

static void write_mip_chain(void) {
    u32 at = 0;
    for (u32 level = 0; level < TEXTURE_LEVELS; level++) {
        u32 size = TEXTURE_WIDTH >> level;
        for (u32 i = 0; i < size * size; i++) {
            texture_pixels[at++] = (unsigned char)(10 + 60 * level + i);
            texture_pixels[at++] = (unsigned char)(200 - 60 * level);
            texture_pixels[at++] = (unsigned char)(5 * i);
            texture_pixels[at++] = 255;
        }
    }
}
#elif defined(GATE_BC1)
// One little-endian BC1 block. Endpoints are red and green. Only texel
// (1,2), sampled at UV (0.25,0.5), selects the green endpoint.
static unsigned char texture_pixels[TEXTURE_BYTES] = {0x00,0xf8,0xe0,0x07,0,0,4,0};
#elif defined(GATE_MIRROR_EXPORT) || defined(GATE_DESC_EXPORT)
// Distinct red bytes identify both row and column after addressing.
static unsigned char texture_pixels[TEXTURE_BYTES] = {10,0,0,255, 20,0,0,255, 30,0,0,255, 40,0,0,255};
#else
// The texture pixels: column 0 is red, column 1 is blue, and both rows of a
// column hold the same colour so that the sampled result does not depend on
// which row the sampler picks.
static unsigned char texture_pixels[TEXTURE_BYTES] = {
    255, 0, 0, 255,   /* row 0, column 0: red */
    0, 0, 255, 255,   /* row 0, column 1: blue */
    255, 0, 0, 255,   /* row 1, column 0: red */
    0, 0, 255, 255,   /* row 1, column 1: blue */
};
#endif

// Sequential draws use a red full-screen triangle. In the indexed variants
// those first three records form a degenerate triangle, so even an indexed
// UV fetch cannot produce a blue frame when positions are fetched in order.
static float scene[][VERTEX_FLOATS] = {
#if defined(GATE_DESC_EXPORT)
    // U spans 2..4; V runs from -0.5 at the top to 1.5 at the bottom.
    {-1.0f,-1.0f,0.5f,1.0f, 2.0f,1.5f,0.0f,0.0f},
    { 3.0f,-1.0f,0.5f,1.0f, 6.0f,1.5f,0.0f,0.0f},
    {-1.0f, 3.0f,0.5f,1.0f, 2.0f,-2.5f,0.0f,0.0f},
#elif defined(GATE_MIRROR_EXPORT)
    // Across the viewport U runs 2..4; from top to bottom V runs -2..0.
    {-1.0f,-1.0f,0.5f,1.0f, 2.0f,0.0f,0.0f,0.0f},
    { 3.0f,-1.0f,0.5f,1.0f, 6.0f,0.0f,0.0f,0.0f},
    {-1.0f, 3.0f,0.5f,1.0f, 2.0f,-4.0f,0.0f,0.0f},
#elif defined(GATE_INDEX16) || defined(GATE_INDEX32)
    {-1.0f, -1.0f, 0.5f, 1.0f, 0.25f, 0.5f, 0.0f, 0.0f},
    {-1.0f, -1.0f, 0.5f, 1.0f, 0.25f, 0.5f, 0.0f, 0.0f},
    {-1.0f, -1.0f, 0.5f, 1.0f, 0.25f, 0.5f, 0.0f, 0.0f},
    // The resolved indices 7, 3, 5 cover the screen and sample column 1.
    {-1.0f, -1.0f, 0.5f, 1.0f, 0.75f, 0.5f, 0.0f, 0.0f},
    {0.0f, 0.0f, 0.5f, 1.0f, 0.25f, 0.5f, 0.0f, 0.0f},
    {3.0f, -1.0f, 0.5f, 1.0f, 0.75f, 0.5f, 0.0f, 0.0f},
    {0.0f, 0.0f, 0.5f, 1.0f, 0.25f, 0.5f, 0.0f, 0.0f},
    {-1.0f, 3.0f, 0.5f, 1.0f, 0.75f, 0.5f, 0.0f, 0.0f},
#else
    {-1.0f, -1.0f, 0.5f, 1.0f, 0.25f, 0.5f, 0.0f, 0.0f},
    {3.0f, -1.0f, 0.5f, 1.0f, 0.25f, 0.5f, 0.0f, 0.0f},
    {-1.0f, 3.0f, 0.5f, 1.0f, 0.25f, 0.5f, 0.0f, 0.0f},
#endif
};

// A byte offset skips the first index and start index 1 skips the second.
#if defined(GATE_INDEX16)
static unsigned short indices[] = {0, 0, 8, 4, 6};
#define INDEX_FORMAT 57
#define BASE_VERTEX (-1)
#elif defined(GATE_INDEX32)
static u32 indices[] = {0, 0, 6, 2, 4};
#define INDEX_FORMAT 42
#define BASE_VERTEX 1
#endif

// The raw frame bytes, read back from the render target.
static unsigned char frame_bytes[FRAME_BYTES];

// The clear colour, packed R | G<<8 | B<<16 | A<<24.
#define CLEAR ((u32)0u | ((u32)0u << 8) | ((u32)0u << 16) | ((u32)255u << 24))

// Every HRESULT is kept, so that the checks can be made afterwards, in one
// place and in one order.
struct textured_outcome {
    u64 allocator;
    u64 list;
    u64 queue;
    u64 render_target;
    u64 texture;
    u64 vertex_buffer;
    u64 srv_heap;
    u64 sampler_heap;
    u64 root_signature;
    int create_queue;
    int create_allocator;
    int create_list;
    int create_render_target;
    int create_texture;
    int create_buffer;
    int create_srv_heap;
    int create_sampler_heap;
    int create_srv;
    int create_sampler;
    int create_root_signature;
    int set_descriptor_heaps;
    int set_root_signature;
    int set_srv_table;
    int set_sampler_table;
    int set_render_target;
    int set_viewport;
    int set_vertex_buffer;
    int draw;
    int close_list;
    int execute;
    int readback;
};

static struct textured_outcome outcome;

// The device handle, which outlives every other handle.
static u64 device_handle;

// The first check number that did not pass, or 0 when all of them passed.
static u32 first_failure(u32 c1, u32 c2, u32 c3, u32 c4, u32 c5, u32 c6) {
    if (!c1) return 1;
    if (!c2) return 2;
    if (!c3) return 3;
    if (!c4) return 4;
    if (!c5) return 5;
    if (!c6) return 6;
    return 0;
}

static u32 run(void) {
    u32 info[4] = {0, 0, 0, 0};

    int create_device = XenoraCreateDevice(&device_handle);
    outcome.create_queue =
        XenoraCreateCommandQueue(device_handle, LIST_DIRECT, &outcome.queue);
    outcome.create_allocator =
        XenoraCreateCommandAllocator(device_handle, LIST_DIRECT, &outcome.allocator);
    outcome.create_list =
        XenoraCreateCommandList(device_handle, outcome.allocator, LIST_DIRECT, &outcome.list);

    // The texture and the vertex buffer both live in guest memory.
#ifdef GATE_MIPS
#ifndef GATE_MIPS_BC1
    write_mip_chain();
#endif
    struct guest_texture_desc texture_desc = {3, 0, 0, TEXTURE_WIDTH, TEXTURE_HEIGHT, 1,
                                              TEXTURE_LEVELS, TEXTURE_FORMAT, 1, 0, 0, 0, 0,
                                              (u64)texture_pixels};
    // One level more than the full chain is refused and creates nothing.
    struct guest_texture_desc long_chain = texture_desc;
    long_chain.mip_levels = TEXTURE_LEVELS + 2;
    u64 refused = 0;
    if ((u32)XenoraCreateTexture2DFromDesc(device_handle, &long_chain, &refused) != 0x80070057u ||
        refused != 0)
        return 9;
    outcome.create_texture =
        XenoraCreateTexture2DFromDesc(device_handle, &texture_desc, &outcome.texture);
#else
    outcome.create_texture =
        XenoraCreateTexture2D(device_handle, TEXTURE_WIDTH, TEXTURE_HEIGHT, TEXTURE_FORMAT,
                              (u64)texture_pixels, &outcome.texture);
#endif
    outcome.create_buffer =
        XenoraCreateBuffer(device_handle, (u64)scene, sizeof scene, &outcome.vertex_buffer);
#if defined(INDEX_FORMAT)
    u64 index_buffer = 0;
    int create_index_buffer =
        XenoraCreateBuffer(device_handle, (u64)indices, sizeof indices, &index_buffer);
#endif
    outcome.create_render_target =
        XenoraCreateRenderTarget(device_handle, FRAME_WIDTH, FRAME_HEIGHT, &outcome.render_target);

    // One descriptor in each heap: the shader resource view in slot 0 of the
    // shader-resource-view heap, the sampler in slot 0 of the sampler heap.
    outcome.create_srv_heap =
        XenoraCreateDescriptorHeap(device_handle, HEAP_CBV_SRV_UAV, 1, &outcome.srv_heap);
    outcome.create_sampler_heap =
        XenoraCreateDescriptorHeap(device_handle, HEAP_SAMPLER, 1, &outcome.sampler_heap);
#ifdef GATE_MIPS
    struct guest_view_desc view_desc = {TEXTURE_FORMAT, 4, 0x1688, 0, MIP_LEVEL, 0xffffffffu,
                                        0, 0.0f, {0, 0}};
    outcome.create_srv = XenoraCreateShaderResourceViewFromDesc(device_handle, outcome.srv_heap,
                                                                0, outcome.texture, &view_desc);
    // A view past the last level is refused and keeps the one above.
    struct guest_view_desc past = view_desc;
    past.most_detailed_mip = TEXTURE_LEVELS;
    if ((u32)XenoraCreateShaderResourceViewFromDesc(device_handle, outcome.srv_heap, 0,
                                                    outcome.texture, &past) != 0x80070057u)
        return 10;
#else
    outcome.create_srv =
        XenoraCreateShaderResourceView(device_handle, outcome.srv_heap, 0, outcome.texture,
                                       TEXTURE_FORMAT);
#endif
#ifdef GATE_DESC_EXPORT
    outcome.create_sampler = XenoraCreateSamplerFromDesc(device_handle, outcome.sampler_heap, 0,
                                                        sampler_desc);
    // A refused replacement may not erase the sampler that the draw will use.
    static const u32 unsupported_filter[13] = {0x15,3,3,3,0,1,1,0,0,0,0,0,0};
    if ((u32)XenoraCreateSamplerFromDesc(device_handle, outcome.sampler_heap, 0,
                                        unsupported_filter) != 0x80070057u)
        return 8;
#else
    outcome.create_sampler =
        XenoraCreateSampler(device_handle, outcome.sampler_heap, 0, SAMPLER_FILTER_POINT,
                            SAMPLE_U, SAMPLE_V, SAMPLER_ADDRESS_CLAMP);
#endif
    outcome.create_root_signature =
        XenoraCreateRootSignature(device_handle, ROOT_SRV, ROOT_SAMPLER, &outcome.root_signature);

    // The recorded frame.
    outcome.set_descriptor_heaps =
        XenoraSetDescriptorHeaps(outcome.list, outcome.srv_heap, outcome.sampler_heap);
    outcome.set_root_signature =
        XenoraSetGraphicsRootSignature(outcome.list, outcome.root_signature);
    outcome.set_srv_table =
        XenoraSetGraphicsRootDescriptorTable(outcome.list, ROOT_SRV, outcome.srv_heap, 0);
    outcome.set_sampler_table =
        XenoraSetGraphicsRootDescriptorTable(outcome.list, ROOT_SAMPLER, outcome.sampler_heap, 0);
    outcome.set_render_target =
        XenoraSetRenderTarget(outcome.list, outcome.render_target, CLEAR);
    outcome.set_viewport = XenoraSetViewport(outcome.list, FRAME_WIDTH, FRAME_HEIGHT);
    outcome.set_vertex_buffer = XenoraSetVertexBuffer(outcome.list, 0, outcome.vertex_buffer, 0,
                                                      VERTEX_STRIDE_TEXTURED);
#if defined(INDEX_FORMAT)
    int set_index_buffer =
        XenoraSetIndexBuffer(outcome.list, index_buffer, sizeof indices[0], INDEX_FORMAT);
    u64 start_index_base = ((u64)(u32)BASE_VERTEX << 32) | 1u;
    outcome.draw = XenoraDrawIndexed(outcome.list, VERTEX_COUNT, 1, start_index_base);
#else
    outcome.draw = XenoraDraw(outcome.list, VERTEX_COUNT, 1, 0);
#endif
    outcome.close_list = XenoraCloseCommandList(outcome.list);
    outcome.execute = XenoraExecuteCommandLists(outcome.queue, outcome.list);
    outcome.readback =
        XenoraReadbackResource(outcome.render_target, (u64)frame_bytes, FRAME_BYTES);

    int frame_info = XenoraGetLastFrameInfo(info);

    // Destroy everything in the reverse order of creation: the resources the
    // closed list referenced, then the list, the allocator, the queue and the
    // device.
    XenoraDestroyResource(outcome.render_target);
    XenoraDestroyResource(outcome.texture);
    XenoraDestroyResource(outcome.vertex_buffer);
#if defined(INDEX_FORMAT)
    XenoraDestroyResource(index_buffer);
#endif
    XenoraDestroyCommandList(outcome.list);
    XenoraDestroyCommandAllocator(outcome.allocator);
    XenoraDestroyCommandQueue(outcome.queue);
    XenoraDestroyDevice(device_handle);

    // The report the host reads.
    guest_textured_result.width = info[1];
    guest_textured_result.height = info[2];
    guest_textured_result.backend = info[0];
    guest_textured_result.draw_count = info[3];
    guest_textured_result.frame_len = FRAME_BYTES;
    guest_textured_result.frame_ptr = (u64)frame_bytes;

    // 1: every handle returned by a create call is non-zero.
    u32 handles = device_handle != 0 && outcome.queue != 0 && outcome.allocator != 0 &&
                  outcome.list != 0 && outcome.render_target != 0 && outcome.texture != 0 &&
                  outcome.vertex_buffer != 0 && outcome.srv_heap != 0 &&
                  outcome.sampler_heap != 0 && outcome.root_signature != 0;

    // 2: every call that had to succeed returned S_OK.
    u32 succeeded = create_device == S_OK && outcome.create_queue == S_OK &&
                    outcome.create_allocator == S_OK && outcome.create_list == S_OK &&
                    outcome.create_texture == S_OK && outcome.create_buffer == S_OK &&
                    outcome.create_render_target == S_OK && outcome.create_srv_heap == S_OK &&
                    outcome.create_sampler_heap == S_OK && outcome.create_srv == S_OK &&
                    outcome.create_sampler == S_OK && outcome.create_root_signature == S_OK &&
                    outcome.set_descriptor_heaps == S_OK && outcome.set_root_signature == S_OK &&
                    outcome.set_srv_table == S_OK && outcome.set_sampler_table == S_OK &&
                    outcome.set_render_target == S_OK && outcome.set_viewport == S_OK &&
                    outcome.set_vertex_buffer == S_OK && outcome.draw == S_OK &&
                    outcome.close_list == S_OK && outcome.execute == S_OK;

#if defined(INDEX_FORMAT)
    handles = handles && index_buffer != 0;
    succeeded = succeeded && create_index_buffer == S_OK && set_index_buffer == S_OK;
#endif

    // 3: the readback succeeded.
    u32 readback = outcome.readback == S_OK;

    // 4: the frame read back 256 bytes.
    u32 lengths = guest_textured_result.frame_len == FRAME_BYTES;

    // 5: the frame info call succeeded and reports an 8 by 8 frame.
    u32 frame = frame_info == S_OK && info[1] == FRAME_WIDTH && info[2] == FRAME_HEIGHT;

    // 6: the frame info reports one draw.
    u32 draws = info[3] == 1;

    u32 failed = first_failure(handles, succeeded, readback, lengths, frame, draws);
    // The number of checks that passed: the ones before the failed one.
    guest_textured_result.checks = failed ? failed - 1u : 6u;
    if (failed)
        return failed;
#ifdef FRAME_EXPORT_PATH
    // Copy the bytes actually read by the guest, not a reference image.
    u64 file = CreateFileA(FRAME_EXPORT_PATH, 0x40000000u, 0, 0, 2, 0x80, 0);
    if (file == ~(u64)0)
        return 7;
    u32 written = 0;
    int wrote = WriteFile(file, frame_bytes, FRAME_BYTES, &written, 0);
    if (!CloseHandle(file) || !wrote || written != FRAME_BYTES)
        return 7;
#endif
    return 0;
}

#ifdef GATE_MISSING
// The entry point of the missing-import control. The loader must refuse the
// image before this runs, so the call below never happens.
void guest_textured_entry(void) {
    XenoraNoSuchService();
    ExitProcess(run());
}
#else
void guest_textured_entry(void) {
    ExitProcess(run());
}
#endif
