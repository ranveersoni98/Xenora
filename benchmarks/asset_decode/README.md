# Asset decode comparison

From the repository root, build the standalone benchmark twice. This keeps
experimental dependencies out of the runtime.

```sh
cargo build --locked --release --manifest-path benchmarks/asset_decode/Cargo.toml --target-dir artifacts/asset-system -j 2
cargo build --locked --release --manifest-path benchmarks/asset_decode/Cargo.toml --target-dir artifacts/asset-mi -j 2 --features mimalloc
for arm in system mi mi system; do "artifacts/asset-$arm/release/asset-decode"; done
```

Each process rotates decoder order across nine trials, reports the median time
to decode 8 MiB, and checks decoded bytes against synthetic source data. The
two zlib paths also reject truncated, corrupt and trailing input. LZ4 uses a
separately encoded block and cannot decode zlib streams.

Local ARM64 observation, milliseconds per 8 MiB, mean of two process medians:

| Allocator | Decoder | 4 KiB | 64 KiB | 1 MiB |
|---|---|---:|---:|---:|
| System | system zlib | 9.348 | 5.076 | 4.605 |
| System | zlib-rs | 11.052 | 6.507 | 6.067 |
| System | LZ4 | 0.455 | 1.034 | 0.889 |
| mimalloc | system zlib | 9.328 | 4.977 | 4.593 |
| mimalloc | zlib-rs | 10.732 | 6.404 | 6.053 |
| mimalloc | LZ4 | 0.423 | 0.961 | 0.872 |

The small allocator differences need confirmation under representative load.
The system zlib path was faster on this corpus. Keep both runtime defaults.
This experiment excludes disk I/O, guest execution, GPU work and memory pressure.
