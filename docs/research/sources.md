# Public graphics sources

Reviewed 2026-11-22. Evidence classes apply to the specific claims in [claims.toml](../claims.toml). The sources below were consulted for original research notes. No upstream files or binary artifacts were imported.

| Publisher and version | Consulted sections | License and access |
|---|---|---|
| Microsoft Learn, GDK 2610 | "GDK Features" on the landing page, Xbox Graphics access notice | Public index. Graphics content explicitly requires NDA program access. [GDK index](https://learn.microsoft.com/en-us/gaming/gdk/?view=gdk-2610), [Graphics topic](https://learn.microsoft.com/en-us/gaming/gdk/docs/features/graphics/gc-graphics-toc?view=gdk-2610) |
| Microsoft, GDK commit `d773744074fb757ef27b2356c9aef5497b14623b` | README discussion of GDKX and licensing | Public README and Microsoft GDK license agreement, dated 2026-11-03. [README](https://github.com/microsoft/GDK/blob/d773744074fb757ef27b2356c9aef5497b14623b/README.MD), [license](https://github.com/microsoft/GDK/blob/d773744074fb757ef27b2356c9aef5497b14623b/LICENSE-EN-US.MD) |
| Microsoft Xbox Advanced Technology Group, Xbox GDK Samples commit `b1e77b6ac10f95b07296025fda171ca2ddc42dbe` | SimpleDeviceAndSwapChain implementation, SimpleCompute implementation notes, HlslCompile ACO section and deserialization implementation | Public. The repository license is MIT, subject to checking exact files if any reuse is proposed. [License](https://github.com/microsoft/Xbox-GDK-Samples/blob/b1e77b6ac10f95b07296025fda171ca2ddc42dbe/LICENSE) |
| Microsoft, Hot Chips 32 (2020), Xbox Wire (2020-07-14) and current Series S product specifications | Series X GPU overview and Dual Compute Unit, Series X architecture announcement, Series S processor specifications | Public, Microsoft copyrighted material. [Hot Chips 32](https://hc32.hotchips.org/assets/program/conference/day1/HotChips2020_GPU_Microsoft_Jeff_Andrews_v2.pdf), [Xbox Wire](https://news.xbox.com/en-us/2020/07/14/a-closer-look-at-xbox-velocity-architecture/), [Series S](https://www.xbox.com/en-US/consoles/xbox-series-s#specs) |
| Microsoft, D3D12 Resource Binding Functional Spec v1.24 (2026-10-27), DirectX-Specs commit `ba0b51cc75e0d2c45e43fa9f4c56f4f609a9ba28` | Binding Model, Descriptor Tables, Root Signature, Using Descriptors Directly in the Root Arguments | CC BY 4.0 repository license. [Specification](https://microsoft.github.io/DirectX-Specs/d3d/ResourceBinding.html), [license](https://github.com/microsoft/DirectX-Specs/blob/ba0b51cc75e0d2c45e43fa9f4c56f4f609a9ba28/LICENSE) |
| Microsoft, DXC commit `915bf4f93a254d920b4bcab75b6b1c622eacd816` | DXIL Container Format under Additional Notes | Public. Repository license starts with the LLVM Release License and includes third-party notices. [DXIL.rst](https://github.com/microsoft/DirectXShaderCompiler/blob/915bf4f93a254d920b4bcab75b6b1c622eacd816/docs/DXIL.rst#dxil-container-format), [license](https://github.com/microsoft/DirectXShaderCompiler/blob/915bf4f93a254d920b4bcab75b6b1c622eacd816/LICENSE.TXT) |
| LLVM Project, rolling online documentation | AMDGPU Processors and AMDHSA code object layout, DXContainer File Header and DXIL Part | Public, documentation licensed under Apache 2.0 with LLVM exceptions except where noted by the project. [AMDGPU](https://llvm.org/docs/AMDGPUUsage.html), [DXContainer](https://llvm.org/docs/DirectX/DXContainer.html), [LLVM license](https://llvm.org/docs/DeveloperPolicy.html#copyright-license-and-patents) |
| Apple, Metal Shader Converter product documentation, 4.0 beta listed | "Your first conversion" | Public documentation. Converter distribution licensing and integration have not been evaluated. [Metal shader converter](https://developer.apple.com/metal/shader-converter/) |

## Startup and runtime source ledger

Reviewed 2026-11-28 for the startup-first slice. These entries record observed
public revisions and access limits. No restricted SDK, leaked document,
firmware, encryption key or proprietary game content was obtained or used, and
no source file was copied into Xenora from these projects.

| Source and observed revision | Use in Xenora | License and verification boundary |
|---|---|---|
| Microsoft Learn, public GDK reference pages for `XGameRuntimeInitialize`, `XGameRuntimeUninitialize`, `XAsyncBegin`, `XAsyncSchedule`, `XAsyncComplete`, `XAsyncGetStatus` and `XAsyncGetResult` | Documented the synthetic Gaming Runtime lifecycle and the XAsync provider operation codes used by the original fixture. | Public documentation only. No authenticated GDK headers, libraries or console access. Agreement with a public page is not agreement with Xbox hardware. |
| `microsoft/GDK`, default branch `Main` at `d773744074fb757ef27b2356c9aef5497b14623b` | Public README and license review only. | Microsoft GDK license agreement dated 2026-11-03; graphics documentation is NDA-program-gated. No code imported and no restricted material accessed. |
| `microsoft/Xbox-GDK-Samples` at `b1e77b6ac10f95b07296025fda171ca2ddc42dbe` | Public sample-structure review only. | MIT repository license, still requiring exact-file license checks before any reuse. No code imported. |
| `utkarshxdev/xcl-mac` at `8862fc3984246005e155beea9b80ec52b74e6fa6` | Compatibility research only. | GPL-2.0-only. It depends on Rosetta, Wine, CrossOver and D3DMetal, all excluded by Xenora's native ARM64 and direct-Metal rules. No code or dependency transplanted. |
| `ivall/xcl` at `bb9a6b4bfc7632b09f3a633e983c86cd72b0fa8f` | Public reconstruction review only. | License and file-level compatibility would need verification before reuse; no code imported. |
| AMD RDNA 2 ISA PDF at `https://www.amd.com/content/dam/amd/en/documents/radeon-tech-docs/instruction-set-architectures/rdna2-instruction-set-architecture.pdf` | Requested specification for the graphics research lane. | Unavailable: HTTP/2 internal error, then a timeout with HTTP/1.1. Recorded as an unavailable source and research task. No retries after the explicit stop instruction and no claim based on that PDF. |

Verification requirements for this ledger:

- Every revision above is an observed public revision on 2026-11-28, not a
  statement about later repository state. Re-observe before relying on it.
- Before copying or adapting any upstream file, verify that exact file's
  license, GPL-3.0-or-later compatibility, copyright notices, source commit and
  required attribution. If any of those are uncertain, do not use the file.
- No entry grants access to authenticated Xbox development material. Xbox
  startup, console hardware behavior and commercial-title compatibility remain
  unknown and outside current evidence.
- Local synthetic fixtures and spec agreement do not constitute independent
  acceptance; claims must keep that evidence class.
