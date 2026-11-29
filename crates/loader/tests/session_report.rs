// SPDX-License-Identifier: GPL-3.0-or-later

use xenora_loader::{
    SessionCompatibilityInput, SessionOutcome, SessionOutcomeKind, SessionStage, SessionStageState,
    session_compat_report_json,
};

fn guest_exit_report() -> String {
    let stages = [
        SessionStage::completed("image_admission", "parsed"),
        SessionStage::completed("image_mapping", "mapped"),
        SessionStage::completed("relocation", "relocated"),
        SessionStage::completed("import_binding", "imports_bound"),
        SessionStage::completed("runtime_initialization", "tls_completed"),
        SessionStage::completed("cpu_execution", "entry_returned"),
        SessionStage::unsupported("graphics_submission", "no guest draw path in this worker"),
        SessionStage::unsupported(
            "frame_presentation",
            "no guest presentation path in this worker",
        ),
    ];
    let mut outcome = SessionOutcome::new(SessionOutcomeKind::GuestExit);
    outcome.guest_status = Some(73);
    outcome.worker_code = Some(73);
    session_compat_report_json(&SessionCompatibilityInput {
        source: "cli",
        protocol: "complete",
        stages: &stages,
        unsupported_capabilities: &["graphics_submission", "frame_presentation"],
        outcome,
        application: None,
        graphics_backend: None,
        open_handles: None,
    })
}

fn rejected_report() -> String {
    let stages = [SessionStage {
        category: "image_admission",
        state: SessionStageState::ObservedIncomplete,
        detail: Some("admission"),
    }];
    let mut outcome = SessionOutcome::new(SessionOutcomeKind::KnownFailure);
    outcome.phase = Some("admission");
    outcome.message = Some("execution denied: program root must be a PE executable");
    outcome.worker_code = Some(125);
    session_compat_report_json(&SessionCompatibilityInput {
        source: "cli",
        protocol: "complete",
        stages: &stages,
        unsupported_capabilities: &[],
        outcome,
        application: None,
        graphics_backend: None,
        open_handles: None,
    })
}

fn partial_report() -> String {
    let stages = [
        SessionStage::completed("image_admission", "parsed"),
        SessionStage::completed("image_mapping", "mapped"),
    ];
    let mut outcome = SessionOutcome::new(SessionOutcomeKind::UnknownWorkerTermination);
    outcome.worker_code = Some(1);
    session_compat_report_json(&SessionCompatibilityInput {
        source: "cli",
        protocol: "partial",
        stages: &stages,
        unsupported_capabilities: &[],
        outcome,
        application: None,
        graphics_backend: None,
        open_handles: None,
    })
}

#[test]
fn accepted_session_report_matches_golden() {
    let json = guest_exit_report();
    println!("ACCEPTED_GOLDEN={json}");
    assert_eq!(
        json,
        include_str!("../../../fixtures/golden/session-compat-cli-guest-exit.json").trim_end()
    );
}

#[test]
fn partial_session_report_matches_golden() {
    let json = partial_report();
    println!("PARTIAL_GOLDEN={json}");
    assert_eq!(
        json,
        include_str!("../../../fixtures/golden/session-compat-partial.json").trim_end()
    );
}

#[test]
fn rejected_session_report_matches_golden() {
    let json = rejected_report();
    println!("REJECTED_GOLDEN={json}");
    assert_eq!(
        json,
        include_str!("../../../fixtures/golden/session-compat-rejected.json").trim_end()
    );
}
