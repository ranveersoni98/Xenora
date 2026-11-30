# Static gap triage

This page interprets the frozen import census described in the
[static import audit README](README.md). It is a **triage**, not a list of
currently missing services and not an assignment of implementation work. Every
count comes from the captured PE bytes; current binding state must be re-derived
before a slice is claimed.

The `C/C++ runtime and module initialization` family is deliberately left to the
existing runtime survey and its open CRT/MSVCP work. This page covers the other
clusters, which are the non-runtime part of the census.

| Priority | Cluster | Slots | Unresolved at capture | Recommended disposition |
| ---: | --- | ---: | ---: | --- |
| 1 | process and thread identity and handles | 16 | 1 | Re-probe; source already mentions the one name. |
| 3 | synchronization | 20 | 0 | Keep as a regression sentinel; no new work from this capture. |
| 4 | clocks and system information | 9 | 1 | Re-probe; source already mentions the one name. |
| 5 | virtual memory and allocation lifecycle | 16 | 10 | Research-only until public `xmem` contracts exist. |
| 6 | C/C++ runtime and module initialization | 306 | 142 | Existing runtime survey; not taken here. |
| 7 | exceptions and unwind | 8 | 6 | Split public RTL surface from live C++-handler lanes. |
| 8 | file and package I/O | 24 | 6 | Re-probe public Win32 names; hold console-only API. |
| 9 | platform services and graphics | 188 | 116 | Research-only middleware census; no invented APIs. |

## Re-probe before implementation

Several captured "missing" names appear in current loader sources, and the
changelog records some of them as already implemented on later revisions. A
source mention alone is still not a passing binding witness. For each row below,
capture a live registry snapshot against `missing_imports.csv` and read the
resulting status before opening an implementation PR.

| Cluster | Captured name | Current triage |
| --- | --- | --- |
| process and thread identity and handles | `IsProcessorFeaturePresent` | Source mention and changelog entry exist; re-probe CPUID-derived answer and API-set aliases. |
| clocks and system information | `GetLogicalProcessorInformation` | Source mention and changelog entry exist; re-probe buffer sizing and single-node record layout. |
| file and package I/O | `GetDiskFreeSpaceExW` | Source mention exists; re-probe canonical and API-set binding. |
| file and package I/O | `GetFileAttributesA` | Source mention exists; re-probe path-resolution behavior. |
| file and package I/O | `MoveFileExW` | Source mention exists; re-probe failure semantics with an open issue on replacement failure. |
| exceptions and unwind | `UnhandledExceptionFilter` | Source mention exists; re-probe before treating it as a gap. |
| exceptions and unwind | `RtlCaptureContext`, `RtlLookupFunctionEntry`, `RtlVirtualUnwind` | Source mentions exist; check each exact API-set spelling separately against the unwind research plan. |
| platform services and graphics | `D3D12XboxCreateDevice`, `GameInput!Ordinal#1` | Source mentions exist; graphics and input work belongs to the existing native lanes. |

## Research-only clusters

### Virtual memory and allocation lifecycle

All ten unresolved slots are `xmem.dll` exports: `XMemAllocDefault`,
`XMemAllocatePhysicalPages`, `XMemFreeDefault`, `XMemFreePhysicalPages`,
`XMemGetWorkingSetStatistics`, `XMemIsToolsMemAvailable`, `XMemMapPhysicalPages`,
`XMemMapPhysicalPagesScatter`, `XMemTransferMemory` and `XMemVirtualAlloc`.
Their exact guest contracts are not established by the static import table and
are not inferred here. The only honest next step is a public-source research
task that records which signatures and failure rules can be documented; no
synthetic physical-page or tools-memory implementation is claimed.

### Platform services and graphics

The 116 unresolved slots are dominated by console middleware: 38
`libHttpClient.GDK.dll`, 23 `Bink2Scarlett.dll`, nine `AcpHal.dll`, seven
`XboxBvhBuilder.dll`, six `MFPlat.DLL`, five `chad.dll`, five `xapu.dll`, four
`amd_fidelityfx_loader_xbox.dll` and three `d3d12_xs.dll`, plus smaller groups
and ordinals. The import table establishes names and counts only. It does not
establish signatures, calling conventions or observable behavior. Treat this
cluster as a census of unknown APIs, not as an implementation backlog. Existing
media, input, graphics and acceleration-structure lanes own the surfaces that
already have public or synthetic contracts.

## Split slices

### Exceptions and unwind

The six captured slots are `UnhandledExceptionFilter`, `RtlCaptureContext`,
`RtlLookupFunctionEntry`, `RtlVirtualUnwind` (the single explicitly unsupported
slot), `__CxxFrameHandler3` and `__CxxFrameHandler4`. The first four are public
Win64/RTL surface and can be triaged against the
[exception and unwind requirements](../../research/exception-handling.md). The
two frame handlers are active Microsoft C++ exception lanes; do not take them
without checking the current handler issues and pull requests.

### File and package I/O

Four of the six names are ordinary Win32 file APIs and should be re-probed
before any new service is written. `MoveFileExW` has a separate open issue about
preserving the destination on failed replacement, so that behavior needs its own
claim. `XCRDAPI.dll!DStorageGetFactory` is a console-specific factory with no
contract in the static data; it stays in research until a public source is
identified.

## Definition of done for any slice

1. Current binding status derived from a live registry snapshot, not from this
   frozen capture.
2. Exact import spelling, DLL and API-set aliases covered, including ordinals.
3. Behavior derived from public documentation or an explicitly synthetic
   contract; unsupported paths refuse instead of silently succeeding.
4. Original guest witness and focused test pass locally; generated inventory
   and changelog are updated in the same change.
5. Evidence class and limitations stated. A static slot becoming registered is
   not agreement with Windows, Xbox hardware or a commercial title.
