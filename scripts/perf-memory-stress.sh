#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
set -eu
cd "$(dirname "$0")/.."

if [ "$(uname -s -m)" != "Darwin arm64" ]; then
    echo 'The memory stress fixtures require native Apple Silicon macOS.' >&2
    exit 1
fi

export CARGO_BUILD_JOBS=${CARGO_BUILD_JOBS:-2}
# Small modeled caps force deterministic failure and recycling without
# exhausting system memory or writing to user data.
cargo test --locked --target aarch64-apple-darwin -p xenora-loader --lib -- \
    wave55_hosted_capacity_is_bounded_and_configurable \
    wave55_recycles_small_cache_without_losing_guest_state \
    dbt_pressure \
    only_shared_semantics_blocks_keep_decoded_instructions \
    wave50_large_commits_and_resident_budget \
    wave51_fill_preflights_permissions_and_resident_budget \
    wave103_decommit_capacity_failure_preserves_bytes \
    phoenix_shared_physical_aliases_and_budget

# The guest integration test runs both resident caps in separate processes.
exec cargo test --locked --target aarch64-apple-darwin -p xenora-loader \
    --test overdrive_sparse_budget_stress -- --exact sparse_budget_stress --nocapture
