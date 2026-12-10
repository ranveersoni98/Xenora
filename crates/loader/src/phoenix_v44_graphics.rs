// SPDX-License-Identifier: GPL-3.0-or-later
// PHOENIX_V44_EXPLICIT_NATIVE. This file is included in graphics.rs.
// Typed, independently declared resource identities; no private descriptor
// interpretation, arbitrary pointer chasing, or success-handle fallback.
include!("phoenix_v44_parts/types.rs");
include!("phoenix_v44_parts/diag.rs");
include!("phoenix_v44_parts/cbv_helpers.rs");
include!("phoenix_v44_parts/impl_v44.rs");
include!("phoenix_v44_parts/tests_v44.rs");
include!("phoenix_v44_parts/v46_plan.rs");
include!("phoenix_v44_parts/impl_v46.rs");
include!("phoenix_v44_parts/tests_v46.rs");
include!("phoenix_v44_parts/relocate_v50.rs");
include!("phoenix_v44_parts/native_tables.rs");
include!("phoenix_v44_parts/tests_v70_dynamic.rs");
include!("phoenix_v44_parts/plan_cache.rs");
