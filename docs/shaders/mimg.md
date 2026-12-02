# MIMG explicit-LOD 2D sampling

`IMAGE_SAMPLE_LZ` and `IMAGE_SAMPLE_L` sample a 2D image at level of detail
zero or at an explicit LOD from the address tuple. The forms are gfx1030
Wave32, non-NSA, with a 2D resource and a point-filtered clamp-to-last-texel
sampler. They are implemented in the decoder, the reference interpreter, the
second independent interpreter, the compute compiler and the native Metal
backend. Nothing here is claimed for Xbox hardware; the expectations come from
AMD's public RDNA 2 guide and are checked against a native Apple GPU.

## Encoding and operands

The decoder accepts only the non-NSA two-dword encoding with DIM 2D, R128,
TFE, LWE and every cache/modifier flag clear, and DMASK 1-15. VDATA is the
first destination VGPR and receives one VGPR per selected DMASK component in
R, G, B, A order. VADDR is `(u, v)` for `IMAGE_SAMPLE_LZ` and `(u, v, lod)` for
`IMAGE_SAMPLE_L`. SRSRC names eight consecutive SGPRs (four aligned) and SSAMP
four consecutive SGPRs (four aligned).

## Resource descriptor (T#)

The bounded scope accepts only:

- type 9 (2D) and format 56 (8_8_8_8 unorm);
- resource level 1 and destination select R, G, B, A;
- base level 0;
- width-1 and height-1 with both reserved high bits zero;
- swizzle/tiling mode 0 (linear);
- minimum LOD 0;
- last level at or above the base level.

The base-address field is address bits 47:8, so the byte offset is
`field << 8` and is always 256-byte aligned; the field is 40 bits wide and
all of it is read. The 256-bit extension words (the further four SGPRs) must
be zero. Each malformed field is a distinct `SamplingError` in the
reference.

Every bit of the descriptor is either checked or required to be zero. The
bits that carry no meaning for the bounded scope are the reserved bit 61, the
reserved bit 94 and the BC swizzle field 123:121; a nonzero extension word is
refused separately. The reference reports the offending bits as a mask.

## Sampler descriptor (S#)

The bounded scope accepts only clamp-to-last-texel on x, y and z (with z equal
to x), normalized coordinates, point xy and z filtering, a point mip filter,
zero LOD bias, minimum LOD 0, and a maximum LOD at or above the last level in
4.8 fixed point. A mip filter of none (0) is refused because it disables
mipmapping and could not select the explicit level.

Every bit of the descriptor is either checked or required to be zero. The
fields the bounded scope does not interpret are the LOD bias 75:64, the LOD
bias high bits 77:76, the LOD bias sec 83:78, force degamma (20), trunc
coord (27), bit 19, the anisotropy, depth compare, filter mode, performance
and border colour fields, and the reserved bits. A set bit among them changes
what real hardware samples, so the reference refuses the descriptor and
reports the offending bits as a mask instead of ignoring them.

## Mapping

Nearest-neighbour point sampling clamps `u` and `v` to `[0, 1]`, scales by the
selected mip's extent and floors:

```
x = min(floor(clamp(u, 0, 1) * width),  width  - 1)
y = min(floor(clamp(v, 0, 1) * height), height - 1)
```

A texel byte converts to binary32 as `byte / 255.0`; a selected component is
written to its destination VGPR as those f32 bits. `IMAGE_SAMPLE_LZ` uses mip
0, and `IMAGE_SAMPLE_L` requires an integral LOD in `[0, last level]`.

## Runtime domain

The CPU reference refuses an explicit LOD that is not an exact integer mip
level (`SamplingError::InvalidLod` for a fractional, negative, out-of-range,
NaN or infinite LOD) and a NaN or infinite coordinate
(`SamplingError::NonFiniteCoordinates`). Both values are guest data read at
run time, so the compiler cannot prove them, and Metal would round or clamp
them instead of failing: the bound sampler sets
`MTLSamplerMipFilter::Nearest`, and its `LodMinClamp` and `LodMaxClamp` pull a
negative or too large LOD into range.

The generated MSL therefore checks the domain before each sample, in the lanes
the compile-time EXEC mask selects. A coordinate is finite when its exponent
bits are not all ones; an explicit LOD is in the domain when its bits are
-0.0 or the exact binary32 value of a level below
`tex0.get_num_mip_levels()` (the backend has already checked that the bound
texture's level count equals the T#'s). Both checks compare raw bits, so they
do not depend on the floating-point mode. A failing lane sets bit 0 (LOD) or
bit 1 (coordinate) of a zeroed fault word at `[[buffer(2)]]`;
`NativeCompute::run_words_sampled` reads the word after completion and
returns an `image sample domain` error instead of the output, matching the
reference's refusal of the whole dispatch. An inactive lane's values do not
fault on either path. The native tests take the LOD from each lane's guest
`v` coordinate under a partial EXEC and cover 0.5, 1.5, the largest binary32
below 1.0, 2.0, 15.0, -1.0, NaN and both infinities, plus NaN and infinite
coordinates for `IMAGE_SAMPLE_LZ`.

Nothing here is claimed for Xbox hardware: the guide does not say how the
hardware rounds a fractional LOD, so the bounded contract refuses it rather
than inventing a rounding rule.

## Translation and Metal

The compute compiler requires the synthetic binding ABI: s[8:15] and s[16:19]
must have been written by `s_buffer_load_dwordx4` from s[0:3] at offsets 0x0,
0x10 and 0x20, with no later write to those SGPRs before the sample. The
generated MSL binds the validated texture and sampler and calls
`tex0.sample(samp0, float2(u, v), level(lod))`. The native backend parses the
same T#/S# words from the input buffer and refuses a descriptor that fails
validation or disagrees with the bound texture (width, height, mip count) or
sampler state.


## Typed integer texel loads

`IMAGE_LOAD` and `IMAGE_LOAD_MIP` are implemented for the same linear RGBA8
unorm 2D T# scope, without a sampler. The encoding is non-NSA, DIM 2D, DMASK
1-15, A16/D16/TFE/LWE/R128/DA and cache flags clear, and `unorm` set: the
public LLVM syntax documentation describes this bit as selecting non-normalized
(integer) addressing. VADDR is `(x, y)` for `IMAGE_LOAD` and `(x, y, mip)` for
`IMAGE_LOAD_MIP`; the words are raw integer coordinates rather than binary32
normalized coordinates. `IMAGE_LOAD` uses the descriptor base level, which is
zero in the bounded T# scope. `IMAGE_LOAD_MIP` uses the raw integer mip word.

The public RDNA 2 guide text available to Xenora does not settle typed-load
behavior for a coordinate or mip outside the resource. Xenora therefore makes
the first contract explicit rather than guessing hardware behavior: an active
lane outside the selected mip extent, or whose mip is outside the descriptor,
receives zero in every DMASK-selected component. In-range RGBA8 texels convert
exactly as `byte / 255.0` in R, G, B, A DMASK order. A malformed descriptor or
a backing store too small for the declared mip chain remains a whole-dispatch
refusal. Inactive EXEC lanes preserve their destinations. Clamping is not used.

The generated MSL binds the texture as `texture2d<float, access::read>`,
checks the mip and integer coordinates before `tex0.read`, and selects zero in
the ternary result. Because Metal texture objects cannot expose sample and
typed-read access through one access qualifier, a compute fixture that mixes
these typed loads with `IMAGE_SAMPLE*` is currently refused. The backend entry
point is `NativeCompute::run_words_typed_image`; it validates the input T#
against the bound texture's width, height and mip count and binds no sampler
or sample fault word.

The two assembled fixtures use a two-level 4x4/2x2 texture whose texel byte is
`(level << 6) | (y << 4) | (x << 2) | channel`. They cover in-range texels,
negative and positive out-of-range coordinates, DMASK channel order, base-level
selection for plain `IMAGE_LOAD`, explicit mip 1 for `IMAGE_LOAD_MIP`, and
CPU-reference/second-interpreter/native-Metal equality. Non-RGBA8 formats,
arrays, cubes, 3D images, NSA, packed addresses, subword results and
cache/control modifiers remain unsupported and are refused.

## Typed integer texel stores

`IMAGE_STORE` and `IMAGE_STORE_MIP` are implemented in the same non-NSA linear
RGBA8 unorm 2D T# scope, without a sampler. VDATA supplies one consecutive
VGPR per DMASK-selected component in R, G, B, A order. VADDR is `(x, y)` for
`IMAGE_STORE` and `(x, y, mip)` for `IMAGE_STORE_MIP`; coordinates and mip are
raw integer words. DMASK 1-15 is supported and selects only which source VGPRs
are read. The public RDNA 2 text defines typed image writes as whole-element
writes: components absent from the DMASK stream are zero-filled rather than
preserving the old texel value.

The public RDNA 2 text available to Xenora does not define the exact normalized
conversion rounding or the result of an out-of-range typed store. Xenora uses
an explicit bounded contract rather than presenting a guess as hardware truth:
finite input components clamp to `[0, 1]`, scale by 255 and round to nearest,
ties to even. NaN and infinite components are refused. An out-of-range x/y
coordinate or mip is also a whole-dispatch refusal. This is deliberately
stricter than the typed-load zeroing rule.

A typed store must complete with `s_waitcnt_vscnt null, 0` before a dependent
typed load or program termination. The compiler rejects a load before that
wait and emits a Metal texture-memory barrier at the wait. Simultaneous stores
from multiple lanes to the same texel are outside the deterministic verified
domain: public ordering is not established, and Metal cannot reproduce a lane
order. The fixtures therefore use unique in-range texel coordinates.

The generated MSL binds the texture as `texture2d<float, access::read_write>`.
It checks active-lane coordinates, mip and finite source bits before writing
and reports violations through a fault word at `[[buffer(2)]]`. A partial
DMASK writes zero for every unselected channel, matching the documented
whole-element write rule inside the unique-texel domain above. Normalized writes use a
canonically quantized value in the lower half of the target byte interval, so
Metal's final normalized-write conversion reproduces Xenora's round-to-nearest-even
byte whether the device conversion truncates or rounds to nearest. The backend
entry point is `NativeCompute::run_words_typed_image_store`; it validates the
input T# against the bound texture, allocates no sampler, and refuses the
dispatch if the fault word is nonzero.

Three assembled fixtures cover base-level full-DMASK stores, explicit-mip
stores and a partial DMASK 5 store whose green and alpha channels must be zero.
They use one-level 8x8 and two-level 8x8/4x4 textures, compare compiler,
production-reference, second-interpreter and native-Metal readback results,
and include an out-of-range native fault test. Stores in other formats,
dimensions, NSA encodings, packed forms and cache/modifier variants remain
unsupported and are refused. Mixing typed images with `IMAGE_SAMPLE*` in one
compute fixture remains refused.

## Bounded LOD-bias sampling

`IMAGE_SAMPLE_B` is implemented only inside a deliberately narrower compute
contract than the full hardware operation. The encoding is the same non-NSA
linear RGBA8 unorm 2D T#/S# scope as `IMAGE_SAMPLE_L`, with DMASK 1-15. Its
three-word non-NSA address tuple is `(bias, u, v)`: the leading word is the
instruction LOD bias and the following two words are the normalized coordinates.

The full instruction adds that bias to the texture unit's implicit derivative
LOD. Xenora's bounded compute contract accepts the operation only when the
compiler can prove the coordinate values wave-uniform. In that domain the
screen-space derivative LOD is zero, so the instruction bias is the effective
level. The CPU interpreters independently enforce the same uniform-coordinate
contract at run time. Non-uniform coordinate data, fractional or out-of-range
bias, non-finite data and nonzero sampler LOD bias remain outside the verified
domain; invalid numeric levels are refused through the same sample-fault word
as `IMAGE_SAMPLE_L`. Because public RDNA 2 material does not define fractional
mip rounding for this path, the bias must be an exact integer level in the
bounded contract.

The generated MSL uses `tex0.sample(..., level(bias))` after the same numeric
domain checks as an explicit-LOD sample. This is not a claim that arbitrary
implicit-LOD compute execution or non-uniform derivative behavior is supported.
The assembled fixture uses wave-uniform u=0.25/v=0.75 and bias 1.0, observes
all four channels of mip 1 texel (0, 1), and passes compiler,
production-reference, second-interpreter, LLVM encoding and native Apple M1 Max
Metal comparison.

## Bounded explicit-derivative sampling

`IMAGE_SAMPLE_D` is implemented for the same non-NSA linear RGBA8 unorm 2D
T#/S# scope, with DMASK 1-15. AMD's public RDNA 2 address-composition rule
gives six contiguous address VGPRs in the order `(dudx, dvdx, dudy, dvdy, u,
v)`: the horizontal-screen derivatives of u and v, then the vertical-screen
derivatives, then the normalized coordinate body. Unlike `IMAGE_SAMPLE_B`,
the coordinates do not need to be wave-uniform because the derivatives are
guest-supplied per lane.

The public text says `_D` supplies derivatives for LOD computation but does
not specify the exact hardware arithmetic or rounding. Xenora therefore does
not claim general AMD hardware LOD behavior. Its bounded translation contract
scales `dudx`/`dudy` by the base-level width and `dvdx`/`dvdy` by the
base-level height with binary32 arithmetic, takes the largest absolute
component, and requires that maximum footprint to be a positive exact power
of two. A negative power selects mip zero as magnification clamping; a
nonnegative power must be below the descriptor mip count. Zero, negative,
non-finite, fractional-power and out-of-range footprints are outside the
verified domain. Negative input derivatives are accepted through their
absolute magnitude.

The generated MSL independently checks finite coordinates and derivatives,
computes the same maximum scaled footprint, extracts the power-of-two exponent
from raw bits, and samples with `level(mip)`. A domain failure sets the same
sample-fault word used by the other bounded samples; inactive EXEC lanes do
not fault or write. The CPU production reference and second interpreter use
separately written arithmetic for the same documented contract.

The assembled fixture uses derivative constants whose scaled footprints are
0.5, 1, 2 and 0.5 texels, so mip 1 is selected while each lane's packed
coordinate body selects the texel. All four DMASK channels match across the
compiler, both CPU interpreters, the LLVM encoding oracle and native Apple
M1 Max Metal readback with API and shader validation. This validates Xenora's
explicit bounded contract on Metal, not unbounded AMD/Xbox derivative behavior.
NSA, other dimensions or formats, comparison variants, cache/modifier bits and
packed forms remain unsupported and are refused.

## Bounded single-component gather

`IMAGE_GATHER4` is implemented for the same non-NSA linear RGBA8 unorm 2D
T#/S# scope as `IMAGE_SAMPLE_LZ`. Its two-word non-NSA address tuple is
`(u, v)`. Unlike an ordinary sample, DMASK must contain exactly one bit: it
selects the single R, G, B or A channel gathered from each texel. The four
results always occupy four consecutive destination VGPRs, independent of the
single DMASK bit. Multi-bit and empty DMASK encodings, packed forms, NSA,
other dimensions and formats, cache/modifier bits and explicit-LOD gather
variants remain unsupported and are refused.

The operation reads the 2x2 footprint used for bilinear filtering at mip zero.
AMD's public RDNA 2 text specifies the single-component 2x2 gather and DMASK
rule but does not state the order of the four returned texels. Xenora therefore
makes the translation contract explicit rather than claiming hidden AMD
evidence: destination slots 0-3 are the samples at unnormalized half-texel
offsets `(-,+)`, `(+,+)`, `(+,-)` and `(-,-)`, the counter-clockwise order
documented by Apple for Metal `texture2d::gather`. This is a bounded Xenora
ordering contract informed by the lowering target, not independently verified
Xbox or AMD hardware evidence.

The generated MSL evaluates `tex0.gather` once for each destination position in
the current scalar-value IR, selects the DMASK channel with Metal's
`component::x/y/z/w` operand and extracts `.x/.y/.z/.w` in the order above.
Because the kernel is compute code, Metal's documented default gather LOD is
zero. Active non-finite coordinates set the existing sample-domain fault word;
inactive EXEC lanes preserve their prior destination values. Clamp addressing
follows the same validated point-filtered sampler descriptor as the other
bounded sampling forms.

The assembled fixture copies the 20-case sampling coordinate grid, observes
all four destination positions of a red gather and then mutates only the valid
DMASK nibble to verify green, blue and alpha selection. CPU production-reference,
second-interpreter, compiler, LLVM encoding and native Apple M1 Max Metal
readback results match, including edge and clamp cases. This validates the
documented Xenora contract on Metal; it does not raise the evidence class of
the unspecified AMD result ordering.

## Resource-information queries

`IMAGE_GET_RESINFO` is implemented for the same linear RGBA8 unorm 2D T#
scope, without a sampler. The encoding is non-NSA, DIM 2D, `unorm` set,
A16/D16/TFE/LWE/R128/DA and cache flags clear. The address tuple is the single
integer mip VGPR. The bounded decoder accepts only DMASK 0xf because the
public RDNA 2 text does not define partial-result behavior for this query.

For a valid mip, the four consecutive destination VGPRs are the level width,
level height, depth and number of mip levels. That forward order follows the
public guide's reverse VGPR notation: VGPRs 3-0 receive
`{num_mip_levels, depth, height, width}`. In the bounded 2D scope depth is
one. The public text does not define the result for a mip outside the
descriptor, so Xenora makes the bounded contract explicit: every one of the
four results is zero for that lane. Inactive EXEC lanes preserve their
destinations. A malformed descriptor remains a whole-dispatch refusal.

The generated MSL binds the texture as `texture2d<float, access::read>` and
uses `tex0.get_width(mip)`, `tex0.get_height(mip)` and
`tex0.get_num_mip_levels()` only after an explicit mip-range test. It binds no
sampler or fault word. The backend reuses
`NativeCompute::run_words_typed_image`, which validates the input T# against
the bound texture width, height and mip count. One assembled fixture covers
mip 0, mip 1, several out-of-range selectors and every destination VGPR; CPU
production-reference, second-interpreter and native Apple M1 Max Metal results
match. Non-RGBA8 formats, arrays, cubes, 3D images, NSA, packed forms and
partial DMASK remain unsupported and are refused.

## Evidence

Local unit tests cover the descriptor refusals and the sampling arithmetic.
The validation suite runs six assembled fixtures (DMASK 1, 8, 5 and 15 at LOD
0, plus `IMAGE_SAMPLE_L` at LOD 0 and 1) through the reference and the second
interpreter, and the native Metal readback compares every destination VGPR of
every case with hand-derived expectations. The compiler tests pin the DMASK
channel order and the level of the generated IR and MSL without a GPU, and a
partially active sample keeps the prior destination value in the lanes the EXEC
mask excludes. The fixtures are assembled with `llvm-mc` and compared with its
disassembly, which also checks the single-component destination text. Local
native sampling verification is on Apple M4 with Metal API and shader validation.
Typed-store, resource-information and gather native verification is on Apple M1 Max with the same validation
layers. Independent acceptance is pending.
