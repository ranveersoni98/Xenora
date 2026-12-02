# Xenora Performance Toolkit (`tools/performance/`)

Isolated performance engineering toolkit built for **Operation OVERDRIVE** on native Apple Silicon (`aarch64-apple-darwin`). It uses Xenora's public CLI, benchmark targets, and kernel `os.wait4` resource accounting without altering active CPU, DBT, runtime, or GPU implementations.

## Capabilities

- **Instructions executed per second (`mips`)** via deterministic clean-room PE32+ execution loops (`xenora run`) and `dbt_bench`.
- **Startup latency** (`cold` vs `warm` process wall time across `xenora info`, `inspect`, `probe`, `run`, and `xenora-bench startup`).
- **Peak resident memory (`ru_maxrss`) and CPU utilization (`(user + sys) / wall`)** collected per child process using `os.wait4`.
- **Performance regression detection & before/after comparisons** with host/arch compatibility checks, direction-aware thresholds (`higher` vs `lower`), and configurable noise floors.
- **Dependency & binary footprint auditing** over `cargo metadata`, binary sizes, and `otool -L` Mach-O framework linkage.
- **Machine-readable JSON reports** (`schema_version: 1`) and **automated Markdown summaries**.

## Usage

```sh
# 1. Run toolkit tests
python3 -m unittest discover -s tools/performance/tests -v

# 2. Collect CLI, guest IPS, and DBT benchmarks into JSON + Markdown
python3 tools/performance/overdrive.py collect \
  --suite cli --suite ips --suite dbt \
  --json-out artifacts/overdrive/baseline.json \
  --md-out artifacts/overdrive/baseline.md

# 3. Collect the full suite including V8 and Metal benchmarks
python3 tools/performance/overdrive.py collect \
  --suite all \
  --json-out artifacts/overdrive/full.json \
  --md-out artifacts/overdrive/full.md

# 4. Compare baseline vs candidate reports (exits 1 if regression detected)
python3 tools/performance/overdrive.py compare \
  artifacts/overdrive/baseline.json \
  artifacts/overdrive/candidate.json \
  --json-out artifacts/overdrive/compare.json \
  --md-out artifacts/overdrive/compare.md

# 5. Audit Cargo & dynamic framework dependencies
python3 tools/performance/overdrive.py deps \
  --json-out artifacts/overdrive/deps.json \
  --md-out artifacts/overdrive/deps.md
```
