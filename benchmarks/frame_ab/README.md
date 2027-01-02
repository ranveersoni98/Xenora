# Present capture A/B comparisons

Use Python 3.9+ with the standard library. For two existing captures:

```sh
python3 benchmarks/frame_ab/compare.py artifacts/A artifacts/B \
  --first 1 --frames 3 --budget-ms 16.67
```

Each directory must contain exactly the requested consecutive `present-seqN.ppm`
files (at least three) and `present.json`. Use the CLI present dump format:
`P6\nWIDTH HEIGHT\n255\n` followed by packed RGB bytes, constant extent at least
8×8. Example timing file for sequences 1 through 3:

```json
{"1":16.3,"2":17.1,"3":41.2}
```

Supply positive finite milliseconds **since the preceding present**, including a
warm-up present before the first measured interval. The driver must measure
these intervals and align the same scene and sequence numbers across runs.
Pixel dumps alone contain no timing information. Capture overhead can affect timing.

For binary captures from `xenora-pe-session --present`, use:

```sh
python3 benchmarks/frame_ab/compare.py A.xpf1 B.xpf1 --xpf1 --first 2 --frames 3
```

Record stdout separately from diagnostics. Both streams must contain frames
1 through 4 in this example, followed by the matching completion record and
EOF. All frame digests and timestamps are checked. Frame 1 supplies the
preceding timestamp; the comparison uses RGB from frames 2–4. Intervals use
monotonic supervisor receipt times and include input and transport delays.
They do not measure display scanout. Use identical input replay across arms.
With `--out --xpf1`, each wrapper emits that binary stream to stdout, saved
as `present.xpf1` beside the stderr log. The pixel dump variable is unset.

For live collection, provide two trusted executable wrappers taking no arguments:

```sh
python3 benchmarks/frame_ab/compare.py ./baseline-driver ./candidate-driver \
  --out artifacts/frame-run --pairs 4 --first 1 --frames 3
```

Use a new output directory. Each wrapper must finish writing both files and
frames under `$XENORA_DUMP_PRESENT_FRAMES` before exiting successfully.
`FRAME_AB_ARM` is A or B; `FRAME_AB_TRIAL` is the zero-based pair index.
Pairs alternate AB then BA (default two pairs, even counts only). See
`<out>/<trial>/<arm>/driver.log` for stdout and stderr.

Wrappers using `xenora profiles launch` can pass `--manifest "$FRAME_AB_MANIFEST"`
before `--` to record the resolved TOML beside each log. The manifest captures
supplied hardware facts and requested switches before and after constraints;
it cannot establish which optimizations ran.

Every invocation gets fresh `XENORA_DBT_CACHE_DIR`, `XENORA_BINARY_ARCHIVE_DIR`
and `XDG_CACHE_HOME` paths under its cache directory (`dbt/`, `archive/`
and `xdg/`). Optionally supply
`--seed artifacts/cache-seed` with that layout, writable contents and no
symlinks. Keep the seed unchanged. macOS attempts `clonefile` for copy-on-write
isolation on supported volumes; the report records ordinary copies and reasons
when cloning is unavailable. Other caches and shared system state remain the
driver's responsibility. Setting the translation cache path opts into persistence.

## Reading stdout

JSON reports per-pair B minus A timing deltas, nearest-rank present interval
percentiles, counts strictly above the budget (default 1000/60 ms) and hitches
strictly above 40 ms. Timing is observation only. No significance test is applied.

Each frame includes RGB peak signal-to-noise ratio (PSNR, `null` for identical
pixels), structural similarity (SSIM, mean across channels and 64 nonoverlapping
tiles using population moments and standard 8-bit constants), and tile mean
absolute errors. Maps are 8×8 in row-major order from top left. Interior frames
include each arm's tile mean absolute deviation from the average of its two
neighbors. Motion and cuts can also raise this flicker indicator. Full-resolution
Python analysis is intended for short bursts.

Exit 0 means exact paired pixel equality only. Shared rendering errors, frozen
frames and shared flicker can still match. Exit 1 reports any pixel difference.
Exit 2 rejects invalid inputs or failed drivers without publishing a comparison,
including missing frames, malformed timings and frames averaging at most 2
across all RGB bytes (which can reject intentionally dark scenes).

Run `python3 benchmarks/frame_ab/test_compare.py -v` for synthetic checks.
