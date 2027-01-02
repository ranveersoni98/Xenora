<h1 align="center">Xenora</h1>

<p align="center">
  Experimental Xbox Series X|S emulation research for Apple Silicon.
</p>

<p align="center">
  <a href="https://github.com/ranveersoni98/Xenora/actions/workflows/ci.yml"><img alt="CI" src="https://github.com/ranveersoni98/Xenora/actions/workflows/ci.yml/badge.svg?branch=main"></a>
  <img alt="Platform: Apple Silicon" src="https://img.shields.io/badge/platform-Apple%20Silicon-black?logo=apple&logoColor=white">
  <img alt="macOS 14+" src="https://img.shields.io/badge/macOS-14%2B-blue?logo=apple&logoColor=white">
  <img alt="UI: SwiftUI" src="https://img.shields.io/badge/UI-SwiftUI-F05138?logo=swift&logoColor=white">
  <img alt="Engine: Rust" src="https://img.shields.io/badge/engine-Rust-000000?logo=rust&logoColor=white">
  <img alt="Graphics: Metal" src="https://img.shields.io/badge/graphics-Metal-black?logo=apple&logoColor=white">
  <a href="LICENSE"><img alt="License: GPL-3.0" src="https://img.shields.io/badge/license-GPL--3.0-blue"></a>
  <img alt="Status: pre-release" src="https://img.shields.io/badge/status-pre--release-orange">
</p>

<p align="center">
  <a href="#getting-started">Getting started</a> ·
  <a href="#project-status">Status</a> ·
  <a href="CONTRIBUTING.md">Contributing</a> ·
  <a href="CHANGELOG.md">Changelog</a>
</p>

---

Xenora is an independent, open-source compatibility research project built primarily in Rust. It combines x86-64 guest execution, PE32+ loading and RDNA 2 shader translation with a native ARM64 and Metal backend.

**No Wine. No CrossOver. No Rosetta. No Vulkan.**

**Special thanks** to [@catminou4](https://github.com/catminou4), [@Swastickc](https://github.com/Swastickc), [@katherinebytes](https://github.com/katherinebytes), [@zachdoxsee](https://github.com/zachdoxsee), [@jelly013](https://github.com/jelly013) and all our [contributors](https://github.com/ranveersoni98/Xenora/graphs/contributors) for their dedication, research, and countless hours of development. Xenora would not be where it is today without you.

> [!CAUTION]
> **Xenora strictly opposes piracy.** We do not distribute copyrighted game files or support unauthorized content, leaked materials or DRM circumvention. Use only legally obtained software. See our [legal policy](docs/legal.md).

## Project status

| Subsystem | Current support |
| :--- | :--- |
| Guest CPU | Bounded x86-64 execution and partial ARM64 recompilation on shared per-thread DBT engines |
| PE loader | Synthetic PE execution and static inspection |
| Runtime | Partial imports, memory, threading and system services; 1:1 host-thread scheduling by default with a cooperative fallback, object-condition waits and attach deferral |
| Concurrency | Per-guest-thread host threads over shared code arenas, a parallel wave dispatcher, preemptive object waits and Mach ULW word parking |
| Audio | [Guest XAudio2 and WASAPI PCM rendering, with opt-in CoreAudio](docs/runtime/xaudio2.md); XMA2 metadata only |
| GPU | Partial RDNA 2 → Metal shader translation |
| Graphics | Offscreen rendering, blending, depth and indexed draws; multiplane present and Metal HUD |
| Textures | Block-compressed texture upload, readback and partial decoding; typed SRV formats are admitted, not all executable |
| Supporting libraries | Durable local save containers, deterministic import generation, deterministic media clocks, package VFS and host-memory telemetry |
| Diagnostics | `xenora doctor` host/Metal/device report with text, JSON and Markdown modes, plus scheduler, wait-manager, job-graph, pool, file-path and ttdb tracing |
| Integration | Persistent synthetic applications and the native macOS SwiftUI app |

The next major goals are broader CPU and GPU coverage, authentic Xbox startup compatibility and reproducible application execution. See the [changelog](CHANGELOG.md) for ongoing development.

## Getting started

**Requirements:** Apple Silicon, macOS 14+, native Rust 1.100+, and Xcode or its Command Line Tools with Swift 6+ and a macOS SDK. Developer tools may require a newer macOS release.

```sh
git clone https://github.com/ranveersoni98/Xenora.git
cd Xenora
scripts/build-app.sh
open build/Xenora.app
```

Select **Run trusted fixture** to verify the guest display using an original test program.

Output modes: plain text by default, `--json` for machine-readable output
(schema version 1), `--markdown` for direct pasting into a GitHub issue,
`--verbose` to add development-tool versions (rustc, cargo, git, clang,
Xcode), `--output PATH` to write the report to a file instead of stdout, and
`--self-test` to run bounded save/import/decoder smoke checks. Doctor never
prints the paths you pass to it, usernames, hostnames, hardware serials, or
save contents, so its output is safe to review and share. Exit codes:
`0` = no failed check, `1` = a check failed, `2` = usage error.

```sh
cargo run --locked -p xenora -- doctor --pe fixtures/pe/delay-imports.exe
cargo run --locked -p xenora -- doctor --self-test
cargo run --locked -p xenora -- doctor --markdown --output doctor-report.md
```

Use `xenora profiles create` to configure the offline user and save ownership
for a synthetic guest. See [named local profiles](docs/runtime/profiles.md#named-local-profiles-for-cli-runs).

Use `xenora saves list --root PATH` to find offline save namespaces. See the
[save management commands](docs/runtime/save.md#save-management-command) for
inspecting, backing up, and restoring one container.

Play the original combined XAudio2 and WASAPI audio fixture on the default
macOS output device:

```sh
cargo run --locked -p xenora -- \
    run --experimental --pe fixtures/pe/audio-stream/audio-stream.exe --max-steps 2000000
```

The guest audio pipeline uses headless PCM capture by default. See the
[guest audio contract](docs/runtime/xaudio2.md) for supported formats and
interfaces.

Run a persistent synthetic session from the terminal:

```sh
cargo run --locked -p xenora --bin xenora-session -- left right left
```

To replay a sequence against an [authored PE guest](docs/runtime/authored-pe-session.md),
save up to 64 unsigned 32-bit decimal inputs, each ending with LF or CRLF.
The launcher reads the inputs from this file instead of standard input,
validates them all before starting the guest, and uses a deterministic guest
clock. An empty file finishes at the initial input boundary.

```sh
printf '10\n21\n10\n' > inputs.txt
cargo run --locked -p xenora --bin xenora-pe-session -- \
    --experimental --pe authored-session.exe --replay inputs.txt
```

## Development

```sh
scripts/bootstrap.sh
cargo build --locked -p xenora
cargo test --locked --workspace
scripts/test-gpu.sh
```

See [Contributing](CONTRIBUTING.md) for toolchain requirements and verification, and [Interface contracts](docs/interfaces.md) for technical details.

## Current limitations

- Commercial or authentic Xbox application execution is **unsupported**. Verified results use independently authored synthetic fixtures and shaders; they are not evidence that any particular title runs.
- Xbox startup, proprietary console containers, cloud saves, account/entitlement services, and DRM-protected content are out of scope and unsupported.
- CPU execution, RDNA 2 translation, and guest runtime services are bounded subsets; unsupported instructions and services fail explicitly rather than reporting fabricated success.
- Results recorded on the development host (Apple M5, macOS 27.3 in `docs/progress.md`) do not transfer automatically to other Apple Silicon generations; `xenora doctor` reports what your machine actually detected.

## Reporting issues

1. Run `cargo run --locked -p xenora -- doctor --markdown` (add `--self-test` for save/import/decoder problems, or `--output doctor-report.md` to save it to a file).
2. Review the generated report before sharing it. Doctor output contains no paths, usernames, hostnames, hardware serials, or save contents by design, but remove anything else you consider sensitive.
3. Open the matching [issue template](https://github.com/ranveersoni98/Xenora/issues/new/choose): bug report, build/installation failure (use this when Xenora does not build, so Doctor cannot run), compatibility, performance, or save/storage.
4. Fill in expected vs actual behavior, exact reproduction steps with synthetic or authorized inputs only, whether the problem is reproducible, and the last known working revision if you know one. Never attach proprietary executables, game assets, save contents, credentials, or confidential material.

## Contributors

[![Contributors](https://contrib.rocks/image?repo=ranveersoni98/Xenora)](https://github.com/ranveersoni98/Xenora/graphs/contributors)

## Repo Stats

![Alt](https://repobeats.axiom.co/api/embed/027d13f64ab7a42c0cae148ef8143ad24985cc88.svg "Repobeats analytics image")

## License

Licensed under [GPL-3.0-or-later](LICENSE). See [third-party notices](THIRD_PARTY_NOTICES.md).

Xenora is independent and is not affiliated with Microsoft, Xbox, Apple or any game publisher.
