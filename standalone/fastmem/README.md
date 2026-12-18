# xenora-fastmem

Standalone guest byte translation for a caller-owned region model. Run
`cargo test --release --target aarch64-apple-darwin` and
`cargo bench --bench lookup --target aarch64-apple-darwin` here.

Implement `Regions` on mapping metadata. Keep backing bytes separate so writes
do not invalidate translations. Use `FastMem::edit` for every map, unmap,
splice, resize or protection change. It invalidates all entries before handing
out mutable access because a single insertion can shift every later index.
Shared access must never change the mapping. Check permissions and bounds
for the entire operation before modifying bytes.

The low 40 guest address bits select a 16-bit directory index, a 12-bit
leaf index and a 12-bit byte offset. Higher addresses use exact search.
Each atomic entry holds a 16-bit epoch, 24-bit region-relative byte offset
of the page start and 24-bit index. Larger values, partial pages and ambiguous
overlays use exact search. The directory has 65,536 slots. Up to 512 leaves
of 32 KiB each are allocated on demand and retained until epoch rollover
or drop. Once full, new directory slots use exact lookup.

The benchmark rotates exact binary search, warmed translation and window lookup over
the same deterministic trace for 11 samples. It measures throughput per
lookup in a synthetic sorted table. It excludes guest data transfer, loader
checks, invalidation and cold fills. Xenora's loader is unchanged.

## Apple Silicon profiling

On the Mac being measured, run
`RUSTFLAGS="-C target-cpu=native" cargo bench --target aarch64-apple-darwin --bench lookup`.
Keep this flag local to the benchmark machine. The default build remains
portable across Apple Silicon generations. Guest pages stay 4 KiB regardless
of host page size.

Each directory entry stores a pointer to a fixed-size array in a OnceLock.
The slot mask proves the array index is in bounds at compile time. This
also removes the slice length from each of the 65,536 directory entries.

## Repeated lookups

After resolving a cacheable address, call `cache.window(address)` once per
batch. The returned view borrows the leaf for the aligned 16 MiB range.
Use `window.resolve(address)` for each byte address. Outside the range it
delegates to ordinary lookup. If no leaf exists, use `cache.resolve`.
Finish using the view before editing mappings. A window never grants access
permissions or guarantees that the entire range is mapped.

Benchmark timing excludes acquiring the view. The 64 and 4,096 region traces
fit one window. The 16,384 region trace spans four windows and keeps the
view on the first one, exercising the out-of-range path.
