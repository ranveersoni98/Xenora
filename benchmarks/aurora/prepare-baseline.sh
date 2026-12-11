#!/bin/sh
# Reconstruct the pre-change streaming crate without changing a worktree.
set -eu
base=${1:?base commit required}
destination=${2:?new destination required}
if [ -e "$destination" ]; then
    printf '%s\n' 'destination already exists' >&2
    exit 1
fi
mkdir -p "$destination"
git archive "$base" crates/streaming | tar -x -C "$destination"
cat > "$destination/crates/streaming/Cargo.toml" <<'MANIFEST'
[package]
name = "xenora-streaming"
version = "0.1.0"
edition = "2024"
[features]
metal-io = []
metal-staging = []
metal-codecs = []
gpu-tests = []
[workspace]
MANIFEST
mkdir -p "$destination/probe/src/bin"
cp benchmarks/aurora/src/bin/files.rs "$destination/probe/src/bin/files.rs"
cat > "$destination/probe/Cargo.toml" <<'MANIFEST'
[package]
name = "aurora-baseline-probe"
version = "0.1.0"
edition = "2024"
[dependencies]
xenora-streaming = { path = "../crates/streaming" }
[workspace]
MANIFEST
