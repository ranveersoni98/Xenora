// SPDX-License-Identifier: GPL-3.0-or-later

//! Issue #453: original C programs use MSVC-style structured exception
//! handling around CPU faults and raised exceptions, through the loader,
//! `__C_specific_handler`, the exception dispatcher and the ARM64 dynamic
//! binary translation.
//!
//! `tests/compat_fixtures/build-guest-c-seh.sh` builds
//! `tests/compat_fixtures/guest_c_seh.c` once per case at -O0, -O1, -O2 and
//! -Os with clang `-fasync-exceptions`. #476 added the unhandled-exception
//! filter, the default action and context-change cases. Each case calls `xenora_note`, which this
//! test registers, to report what ran, and exits with its own status.
//!
//! The expected notes and statuses are literals written from the program's
//! source, where each case states them, and from the documented exception
//! codes and access-violation parameters. Nothing here is taken from a run.
//! The test fails, and does not skip, when the toolchain is missing.

use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, Mutex, OnceLock};
use xenora_loader::cpu::ExitReason;
use xenora_loader::imports::ImportRegistry;
use xenora_loader::services::{MockClock, ServicesState, register_standard_services};
use xenora_loader::startup::{
    StartupLayout, StartupResult, run_synthetic_startup,
    run_synthetic_startup_interpreted_scheduled,
};

const BUDGET: usize = 1_000_000;
const IMAGE_BASE: u64 = 0x2_5000_0000;
const LEVELS: [&str; 4] = ["O0", "O1", "O2", "Os"];

/// Which execution engine runs the guest: the native DBT, or the
/// scheduler-driven interpreter.
#[derive(Clone, Copy)]
enum Engine {
    Dbt,
    Interpreter,
}

/// Stands for "the address of the faulting instruction", which the program
/// notes and the test checks lies inside the image.
const IN_IMAGE: u64 = u64::MAX;

fn built() -> &'static PathBuf {
    static OUT: OnceLock<PathBuf> = OnceLock::new();
    OUT.get_or_init(|| {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
        let build = Command::new("sh")
            .arg(root.join("tests/compat_fixtures/build-guest-c-seh.sh"))
            .current_dir(&root)
            .output()
            .expect("run tests/compat_fixtures/build-guest-c-seh.sh");
        assert!(
            build.status.success(),
            "the guest C SEH programs did not build:\n{}{}",
            String::from_utf8_lossy(&build.stdout),
            String::from_utf8_lossy(&build.stderr)
        );
        root.join("artifacts/guest-c-seh")
    })
}

fn run(name: &str, engine: Engine) -> (StartupResult, Vec<u64>) {
    let bytes = std::fs::read(built().join(format!("{name}.exe"))).expect("read the guest program");
    let state = Arc::new(ServicesState::new(Arc::new(MockClock::new(0))));
    let mut registry = ImportRegistry::new();
    register_standard_services(&mut registry, Arc::clone(&state));
    let notes = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&notes);
    registry.register("xenora_seh.dll", "xenora_note", move |args, _, _| {
        sink.lock().unwrap().push(args.rcx);
        Ok(0)
    });
    // Loaded away from its preferred base, so relocated handler and scope
    // addresses matter.
    let layout = StartupLayout {
        image_base: IMAGE_BASE,
        stack_top: 0x2_0001_0000,
        tls_base: 0x3_0000_0000,
    };
    let result = match engine {
        Engine::Dbt => run_synthetic_startup(&bytes, layout, registry, BUDGET),
        Engine::Interpreter => run_synthetic_startup_interpreted_scheduled(
            &bytes,
            layout,
            registry,
            state,
            BUDGET,
            64,
            |_| {},
        ),
    }
    .unwrap_or_else(|error| panic!("{name}: {error}"));
    let notes = notes.lock().unwrap().clone();
    (result, notes)
}

fn in_image(result: &StartupResult, address: u64) -> bool {
    let size = u64::from(result.image.pe.size_of_image);
    (IMAGE_BASE..IMAGE_BASE + size).contains(&address)
}

/// Run `case` on `engine` at every level and check its exit and its notes.
fn check_on(case: &str, engine: Engine, exit: ExitReason, expected: &[u64]) {
    for level in LEVELS {
        let name = format!("guest-c-seh-{case}-{level}");
        let (result, notes) = run(&name, engine);
        assert_eq!(
            result.execution.exit_reason, exit,
            "{name}: notes so far {notes:x?}"
        );
        assert_eq!(notes.len(), expected.len(), "{name}: notes {notes:x?}");
        for (index, (&note, &want)) in notes.iter().zip(expected).enumerate() {
            if want == IN_IMAGE {
                assert!(in_image(&result, note), "{name}: note {index} {note:#x}");
            } else {
                assert_eq!(note, want, "{name}: note {index}, notes {notes:x?}");
            }
        }
        if matches!(engine, Engine::Dbt) {
            assert!(result.dbt_metrics.blocks_compiled > 0, "{name}: no block");
        }
    }
}

/// Run `case` at every level and check its exit and its notes.
fn check(case: &str, exit: ExitReason, expected: &[u64]) {
    check_on(case, Engine::Dbt, exit, expected);
}

/// The cases that must behave identically on the native DBT and the
/// interpreter run on both.
fn check_both(case: &str, exit: ExitReason, expected: &[u64]) {
    check_on(case, Engine::Dbt, exit, expected);
    check_on(case, Engine::Interpreter, exit, expected);
}

#[test]
fn a_divide_by_zero_in_try_except_is_caught() {
    check("divide", ExitReason::ProcessExit(42), &[0xC000_0094]);
}

#[test]
fn a_declining_filter_passes_the_fault_to_the_caller() {
    check("search", ExitReason::ProcessExit(43), &[2, 3, 4]);
}

/// Xenora's default action (#476), a documented policy: a fault no filter
/// accepts, with no unhandled-exception filter set, ends the process with the
/// exception code as its status, the registers left at the faulting
/// instruction, after every filter ran.
#[test]
fn a_fault_no_filter_accepts_ends_the_process_with_its_code() {
    for level in LEVELS {
        let name = format!("guest-c-seh-unhandled-{level}");
        let (result, notes) = run(&name, Engine::Dbt);
        assert_eq!(
            result.execution.exit_reason,
            ExitReason::ProcessExit(0xC000_0094),
            "{name}"
        );
        assert_eq!(notes, [5], "{name}");
        assert!(
            in_image(&result, result.execution.final_state.rip),
            "{name}: stopped at {:#x}",
            result.execution.final_state.rip
        );
    }
}

#[test]
fn an_access_violation_reports_write_read_and_execute() {
    check(
        "write_fault",
        ExitReason::ProcessExit(44),
        &[0xC000_0005, 2, 1, 0x1230, IN_IMAGE],
    );
    check(
        "read_fault",
        ExitReason::ProcessExit(45),
        &[0xC000_0005, 2, 0, 0x1238, IN_IMAGE],
    );
    // An instruction fetch: the faulting address is the instruction's own.
    check(
        "execute_fault",
        ExitReason::ProcessExit(46),
        &[0xC000_0005, 2, 8, 0x1240, 0x1240],
    );
}

#[test]
fn ud2_under_a_constant_filter_is_an_illegal_instruction() {
    check("illegal", ExitReason::ProcessExit(47), &[0xC000_001D]);
}

#[test]
fn a_termination_handler_runs_after_the_filter_and_before_the_handler() {
    check(
        "finally_across_frames",
        ExitReason::ProcessExit(48),
        &[10, 13, 11, 14],
    );
    check(
        "finally_same_frame",
        ExitReason::ProcessExit(49),
        &[30, 32, 20, 23, 21, 24],
    );
}

#[test]
fn a_filter_can_continue_execution_after_a_raise() {
    check("continue_execution", ExitReason::ProcessExit(50), &[41, 40]);
}

#[test]
fn the_unhandled_exception_filter_can_continue_execution() {
    check(
        "filter_continue",
        ExitReason::ProcessExit(51),
        &[0xE000_5EA3, 61],
    );
}

#[test]
fn debug_break_dispatches_a_continuable_breakpoint() {
    check(
        "debug_break",
        ExitReason::ProcessExit(0x8000_0003),
        &[0x8000_0003, 67],
    );
}

#[test]
fn execute_handler_and_continue_search_take_the_default_action() {
    check(
        "filter_execute",
        ExitReason::ProcessExit(0xC000_0094),
        &[62, 0xC000_0094],
    );
    check("filter_search", ExitReason::ProcessExit(0xE000_5EA4), &[63]);
}

#[test]
fn context_changes_apply_when_execution_continues() {
    check("filter_context", ExitReason::ProcessExit(52), &[64]);
    check("except_context", ExitReason::ProcessExit(53), &[64]);
}

/// Xenora's policy: an exception raised inside the unhandled-exception
/// filter does not call the filter again and takes the default action.
#[test]
fn an_exception_inside_the_filter_takes_the_default_action() {
    check("filter_nested", ExitReason::ProcessExit(0xE000_5EA7), &[66]);
}

/// A vectored handler runs before any SEH frame. Continue-execution resumes
/// from its edited context; continue-search hands the exception to SEH. The
/// 0x406d1388 thread-naming raise still returns to its caller.
#[test]
fn a_vectored_handler_can_continue_or_decline() {
    check(
        "veh_continue",
        ExitReason::ProcessExit(54),
        &[0xC000_0005, 64],
    );
    check(
        "veh_search",
        ExitReason::ProcessExit(55),
        &[71, 70, 72, 1, 1],
    );
    check("thread_name", ExitReason::ProcessExit(56), &[80]);
}

#[test]
fn wave65_instruction_breakpoint_is_caught() {
    check(
        "breakpoint_handled",
        ExitReason::ProcessExit(65),
        &[0x8000_0003],
    );
}

#[test]
fn wave65_unhandled_breakpoint_stops_process() {
    check(
        "breakpoint_unhandled",
        ExitReason::ProcessExit(0x8000_0003),
        &[68],
    );
}

/// A faulting store leaves RAX and RBX as the instruction read them, and
/// continue-execution restores the handler's MXCSR and full EFLAGS edit. The
/// retargeted store completes, PUSHFQ reports the restored CF, ZF and DF, and
/// a second fault's context still carries MXCSR and the unmodelled IF bit.
#[test]
fn a_store_fault_resumes_with_the_edited_context() {
    check_both(
        "store_resume",
        ExitReason::ProcessExit(59),
        &[
            0x1122_3344_5566_7788, // RAX at the fault
            0x1230,                // RBX at the fault: the unmapped address
            0x9FC0,                // MXCSR at the fault
            0x48,                  // the faulting instruction's first byte
            0x441,                 // CF, ZF and DF after the resume
            0x1122_3344_5566_7788, // the retargeted store landed
            0x5F80,                // MXCSR read back by the guest
            0x5F80,                // MXCSR in the next fault's context
            1,                     // IF survived in the next fault's context
        ],
    );
}

/// A faulting load does not write its destination register, and after
/// the handler retargets the source the load completes.
#[test]
fn a_read_fault_resumes_with_the_edited_context() {
    check_both(
        "read_resume",
        ExitReason::ProcessExit(58),
        &[
            0x0123_4567_89AB_CDEF, // RAX: the sentinel, not a partial load
            0x1238,                // RBX: the unmapped address
            0xDEAD_BEEF_CAFE_F00D, // the retargeted load
        ],
    );
}

/// A faulting `rep movsb` leaves RSI, RDI and RCX at the first element
/// and writes nothing; after the handler retargets RDI the whole copy
/// completes and the pointers and count are exact.
#[test]
fn a_rep_string_fault_resumes_with_the_edited_context() {
    check_both(
        "rep_resume",
        ExitReason::ProcessExit(58),
        &[
            0,      // the destination buffer is untouched
            0,      // RSI - source
            0x1238, // RDI: the unmapped destination
            4,      // RCX
            0x11, 0x22, 0x33, 0x44, // the completed copy
            4,    // RSI - source
            4,    // RDI - destination
            0,    // RCX
        ],
    );
}
