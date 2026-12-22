// SPDX-License-Identifier: GPL-3.0-or-later

// Command submission, synchronization and retirement for the Phoenix V36
// graphics queue. The implementation lives in `submit_sync_parts/`, split by
// concern and textually included here so every part shares this module's
// scope (the same pattern as `dbt_parts/` and `graphics/frame/`).

include!("submit_sync_parts/diagnostics.rs");
include!("submit_sync_parts/dispatch_runs.rs");
include!("submit_sync_parts/counters.rs");
include!("submit_sync_parts/descriptor_table.rs");
include!("submit_sync_parts/guest_records.rs");
include!("submit_sync_parts/command_preflight.rs");
include!("submit_sync_parts/submit.rs");
include!("submit_sync_parts/v36_apply_at.rs");
include!("submit_sync_parts/v36_apply_command.rs");
include!("submit_sync_parts/draw_commit.rs");
include!("submit_sync_parts/finish_list.rs");
