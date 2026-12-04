# Texture sampler state

`xenora-texture::SamplerDesc` is the backend-independent typed sampler contract.
`xenora-metal::MetalSampler` validates that contract before creating a native
`MTLSamplerState`.

## Currently represented state

The descriptor covers point/linear minification, magnification and mip filtering,
U/V addressing, the three Metal border colours, explicit mip selection for
interfaces that support it, LOD clamps, maximum anisotropy and LOD bias.

Maximum anisotropy is bounded to `1..=16`. One is the backward-compatible
default. Native Metal sampler creation programs `MTLSamplerDescriptor.maxAnisotropy`.
Anisotropic filtering quality and the exact sample footprint are implementation
defined by the GPU; Xenora does not invent a portable texel-exact anisotropic
reference model.

LOD bias is represented as a finite value in Apple's documented
`-16.0..=15.999` range. The software reference sampler adds the bias before
LOD clamping, which makes the intended semantic testable independently of a
GPU. The default remains zero.

## Native LOD-bias boundary

The current fixed sampler binding path does **not** claim end-to-end native
LOD-bias support. During local investigation on an Apple M1 Max with macOS
27.2.1, a fixed `setFragmentSamplerState` binding produced unchanged implicit
mip selection for sampler bias values of -1, 0 and +1 even though the sampler
descriptor property read back the configured value. That experiment does not
prove the feature is impossible; Metal shader-converter descriptor tables carry
LOD bias separately, so a future argument-buffer/descriptor-table binding path
may support it.

Until such a path is implemented and verified, `MetalSampler::new` rejects a
nonzero `lod_bias` explicitly instead of silently creating a sampler whose
observed fixed-binding behavior does not apply the bias. This rejection is a
capability boundary in the current backend, not a judgement that LOD bias is
invalid in the typed contract.

## Comparison sampling

Comparison sampler state and shader-visible `sample_compare` plumbing are not
implemented by this infrastructure. They require a separate depth-format and
shader-interface package.

## Verification

CPU tests cover descriptor defaults, anisotropy bounds, LOD-bias range and
malformed floating-point values. Software-reference tests cover biased mip
selection. Native Metal tests cover ordinary sampling compatibility, valid
anisotropic sampler creation and explicit rejection of nonzero LOD bias before
fixed sampler binding.
