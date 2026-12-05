# Guest triangle ray tracing

`xenora_graphics.dll` exposes a synthetic, synchronous Win64 ABI for authored
indexed triangle geometry. The software backend builds bottom-level and
top-level bounding volume hierarchies (BLAS and TLAS). The native backend
builds Metal primitive and instance acceleration structures and traces through
a compute intersector. This contract belongs to Xenora. It carries no claim
of compatibility with DXR, console shaders or an Xbox runtime.

## ABI

Every export returns a 32-bit HRESULT. All memory fields are little-endian;
pointers and handles are 64-bit guest values. Counts and flags are 32-bit
unsigned values. Output handles and the BLAS handle list require 8-byte
alignment, instance/ray/hit records require 4-byte alignment, the BLAS
descriptor requires 8-byte alignment, and vertex/index buffers require
alignment of 4 bytes and the selected index width, respectively.

| Export | Arguments | Effect |
| --- | --- | --- |
| `XenoraRaytracingQuerySupport` | `outSupported` | Writes a u32 (0 or 1) for the active backend. |
| `XenoraCreateBlas` | `desc, outHandle` | Snapshots the indexed triangles and builds a BLAS. |
| `XenoraCreateTlas` | `blasHandles, blasCount, instances, instanceCount, outHandle` | Builds a TLAS retaining the listed BLAS handles. |
| `XenoraUpdateTlasInstances` | `tlas, blasHandles, blasCount, instances, instanceCount` | Rebuilds the TLAS in place, preserving its handle; the BLAS objects are reused and failure leaves the previous scene available. |
| `XenoraTraceRays` | `tlas, rays, rayCount, flags, outHits` | Writes one closest-hit record per ray, in input order. |
| `XenoraDestroyAccelerationStructure` | `handle` | Releases a TLAS or an unreferenced BLAS. |

HRESULTs are `0x00000000` (success), `0x80070057` (invalid argument, handle or
guest range), `0x80070005` (object still referenced or backend change during a
live scene), `0x8007000e` (resource budget), `0x80070032` (native ray tracing
unavailable), and `0x80004005` (backend failure). Handles are scoped to a
graphics context and never reused. BLAS destruction is refused while any
live TLAS lists it. Different object types cannot be interchanged.

The reference path supports ray tracing. The native mode queries
`MTLDevice.supportsRaytracing` at runtime and requires the installed native
adapter. On unsupported devices the query writes zero, and native operations
fail instead of switching to CPU. All work completes before the call returns.

### BLAS descriptor (40 bytes)

| Offset | Type | Meaning |
| --- | --- | --- |
| 0 | u64 | Vertex buffer address. |
| 8 | u64 | Index buffer address. |
| 16 | u32 | Vertex count, 1–196,608. |
| 20 | u32 | Vertex stride, a multiple of 4 in 12–256. Three f32 coordinates begin each record. |
| 24 | u32 | Index count, a positive multiple of 3, at most 196,608. |
| 28 | u32 | Index width, 2 or 4 bytes. |
| 32 | u32 | Flags, bit 0 marks the geometry opaque. |
| 36 | u32 | Reserved, zero. |

The last vertex may end immediately after the third coordinate. Every index
must be below the vertex count. Degenerate triangles are allowed. Position
components must be finite with magnitude at most 1e18.

### Instance record (64 bytes)

| Offset | Type | Meaning |
| --- | --- | --- |
| 0 | f32[12] | Row-major 3×4 object-to-world transform. |
| 48 | u32 | Index into the supplied list of BLAS handles. |
| 52 | u32 | Visibility mask, 0–255. |
| 56 | u32 | Flags, bit 0 forces opaque geometry, bit 1 disables triangle facing cull. |
| 60 | u32 | Reserved, zero. |

Each instance list contains 1–1,024 records over 1–64 BLAS handles. Transform
components must be finite with magnitude at most 1e18; the absolute linear
determinant must be at least 1e-12. Both backends use an error-free expansion
of the binary32 matrix's signed triple products to reject cancellation-hidden
singular transforms. An instance ID is its zero-based list
position. Translation, rotation, scaling and shear are admitted by this
affine contract.

### Ray record (48 bytes) and hit record (32 bytes)

| Ray offset | Type | Meaning |
| --- | --- | --- |
| 0 | f32[3] | World-space origin. |
| 12 | f32 | Minimum parameter. |
| 16 | f32[3] | Non-zero world-space direction. Unit length is unnecessary. |
| 28 | f32 | Maximum parameter. |
| 32 | u32 | Visibility mask, 0–255. |
| 36 | u32[3] | Reserved, zero. |

A batch has 1–65,536 rays. Origin and direction components must be finite
with magnitude at most 1e18. Both interval parameters must be finite and
ordered, with `0 <= tMin <= tMax`. A ray tests an instance only when the
bitwise intersection of their masks is nonzero.

The trace flags use bits 0–1 for facing cull (0 neither, 1 back, 2 front,
3 invalid) and bit 2 for opaque-only. A triangle is front-facing when its
indexed world-space normal points against the ray direction. A negative
linear determinant reverses facing. Without opaque-only, all triangles
are treated as opaque. Reserved flag bits must be zero.

| Hit offset | Type | Meaning |
| --- | --- | --- |
| 0 | u32 | 1 on hit, otherwise the entire record is zero. |
| 4 | f32 | Ray parameter, for `origin + distance * direction`. |
| 8 | u32 | Primitive ID (triangle position in the mesh). |
| 12 | u32 | Instance ID (position in the TLAS list). |
| 16 | f32[2] | Barycentric weights for triangle vertices 1 and 2. Vertex 0 has weight 1−u−v. |
| 24 | u32[2] | Reserved, zero. |

The caller can batch primary and secondary shadow rays, then compose RGBA8
pixels using their hit records. The original PE witness
`fixtures/pe/guest-raytracing.c` does this with a ground plane, an indexed
closed box and three placed instances, before and after moving one instance.
It leaves the resulting pixels and records in a guest-memory report.

## Limits and verification

Class A local evidence (`CLAIM-GUEST-RAYTRACING-METAL`): on one Apple M1 Max
with macOS 27.2.1 and Metal API and shader validation enabled, both PE tests
passed. The interpreter and ARM64 DBT reference reports matched byte for
byte. Native Metal matched the independently calculated 40 records and
the 16 RGBA8 pixels, and matched the reference within the tolerances below.
The native persistent-backend tests additionally covered reflected
culling and count/byte budget refusal and reclamation. The normal
`xenora run --pe fixtures/pe/guest-raytracing.exe --experimental` entry
also reached guest exit 0 with both `--graphics-backend reference` and
`--graphics-backend metal`. The witness composes pixels into its guest
report, so it does not submit a presentation. Maintainer acceptance is pending.

Each backend limits live structures to 64 BLAS and 16 TLAS with a 64 MiB
live structure budget. The CPU budget accounts for owned triangle, instance
and hierarchy storage. The native budget accounts for Metal acceleration
structure allocations. In both backends the old TLAS still counts during a replacement.
Each native build also bounds Metal scratch allocations to 64 MiB.

The CPU implementation uses deterministic median AABB subdivision with
binary64 affine inversion and triangle intersection. Affine AABB transforms
and slab calculations round outward at each arithmetic step. Equal-distance CPU
hits are ordered by instance and primitive IDs. Independently calculated
CPU tests exercise the BVH against an exhaustive world-space reference.
Exact IDs and hit/miss are compared between CPU and Metal on scenes with
unambiguous intersections. The numerical tolerance for distance is 1e-4
times max(1, absolute reference parameter), and for barycentric weights it
is 1e-4 absolute. The PE scene uses discrete colour and shadow decisions;
its RGBA8 output is compared byte for byte.

Rebuild and validate the original PE using native clang and LLD:

```sh
fixtures/pe/build-guest-raytracing.sh --check
cargo test --locked -p xenora-ref --test raytracing
cargo test --locked -p xenora-loader --test guest_raytracing
MTL_DEBUG_LAYER=1 MTL_SHADER_VALIDATION=1 cargo test --locked -p xenora-loader --features gpu-tests --test guest_raytracing -- --test-threads=1
```

The contract covers triangle geometry and synchronous traces/rebuilds.
Exact shared-edge, interval-boundary and equal-distance behavior on Metal
is outside the bounded parity evidence. Extreme coordinates, cancellation
when applying an affine inverse, and ill-conditioned transforms can lose
precision even in binary64. Parity is established for the tested unambiguous
scenes and does not guarantee exact geometric arithmetic for every input. Dedicated GPU ray
tracing units, DXR pipelines, shader tables, procedural geometry, refit and
Xbox execution remain outside this contract. Game execution is unsupported.
