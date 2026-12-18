# Fastmem loader harness

Run from this directory on native Apple Silicon. The separate workspace
uses the local loader and fastmem sources with its own lockfile.

```sh
cargo test --locked --release --target aarch64-apple-darwin -j 4
cargo run --locked --release --target aarch64-apple-darwin -j 4
```

The test and executable run the same deterministic sequence of 512 edits.
GuestMemory supplies expected values and errors. A separate dense byte model
uses fastmem to translate each byte and preflights all eight bytes before
writing. Verification checks the full backing after each round, including
bytes behind permission faults. The fixtures use nonoverlapping, eight-byte
aligned region sizes. They exercise partial pages, adjacent mappings, holes,
read-only pages and address overflow.

Mapping uses the public loader API directly. Removal, protection and resize
are simulated by rebuilding GuestMemory from its own surviving bytes because
those operations are private. The model retains the same cache and advances
its epoch through edit. This cannot test loader-internal invalidation hooks,
guard pages, sparse mappings or execution.

The executable then measures public read_u64 and write_u64 calls on 64 and
4,096 dense pages. The comparison adds a black-boxed fastmem lookup of the
starting address before the identical loader call. Both paths still pay
for loader resolution. The difference measures probe overhead and timing
noise, not the effect of replacing the resolver. Each sample uses the same
262,144 addresses at offset 128. After one warmup pair, 11 pairs alternate
order. Output reports median nanoseconds per operation and sample variance.
