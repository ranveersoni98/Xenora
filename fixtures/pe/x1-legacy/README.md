# Legacy X1–X6 fixtures

These byte-built PE32+ images and their generators were originally used by the
retired `experiments/x1` prototype driver. They are retained because the
production PE parser still uses them as malformed-input and fixed-base layout
witnesses:

- `crates/loader/tests/pe_validation.rs` parses and maps `x2.exe` through
  `x6.exe` with the production `ParsedPe` implementation.
- CI runs `x2.py`, `x3.py`, `x4.py`, `x5.py` and `x6.py` in `--check` mode, so
  every committed image is reproducible from its authored generator.
- `check.sh` regenerates the two raw x86-64 encodings from `x1.s` with a native
  ARM64 LLVM and compares them with `wrap.bin` and `nonwrap.bin`.

No prototype driver is needed. The retired prototype's coverage map is in
[`docs/testing/x1-retirement.md`](../../../docs/testing/x1-retirement.md). These
are original synthetic fixtures; no proprietary executable is included.
