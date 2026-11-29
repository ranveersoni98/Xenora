// SPDX-License-Identifier: GPL-3.0-or-later

//! V6: the original interactive scene in `fixtures/pe/acceptance-interactive`
//! on XTRE's persistent session, which is the shared persistent-session ABI.
//!
//! A host model written from the guest's description predicts the application
//! state and the projected triangle after every input. Each frame must match
//! the triangle's coverage exactly; a pixel centre lying on an edge may be
//! either colour, because no tie rule is assumed. Replays and concurrent
//! sessions must reproduce their frames byte for byte.

use std::path::Path;
use std::process::{Command, Stdio};

use xenora_loader::graphics::GraphicsBackendId;
use xenora_xtre::{
    ApplicationConfig, FailurePhase, FirstFailure, GraphicsBackend, PersistentFrame,
    PersistentInputs, PersistentReport, PersistentSession,
};

use crate::raster::{Coverage, Rgba, SIZE, Triangle, coverage};
use crate::record::{Failure, FailureClass, Record, digest};

pub const GUEST: &[u8] =
    include_bytes!("../../../fixtures/pe/acceptance-interactive/interactive.exe");
const FIXTURE: &str = "fixtures/pe/acceptance-interactive/interactive.exe";
const JOURNAL: &str = r"C:\v6.bin";
const LIMITATIONS: &str = "One flat triangle per frame (no accumulation, no hosted textured draws). \
     Inputs are supplied as values; no physical keyboard or controller, native window or app \
     presentation is exercised.";
/// The shared protocol's input limit.
pub const FRAMES: usize = 64;
/// Shutdown keeps an event open.
const KEEP_HANDLE: u32 = 0x4000_0000;
/// One input is presented without a draw.
const NO_DRAW: u32 = 0x8000_0000;
const RED: Rgba = [255, 0, 0, 255];

/// The application state the guest journals after each input.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Model {
    camera: [i32; 3],
    turn: i32,
    colour: i32,
    wobble: i32,
    ticks: i32,
}

impl Model {
    pub fn apply(&mut self, input: u32) {
        let step = |bit: u32| i32::from(input & bit != 0) * 2;
        let [x, y, z] = &mut self.camera;
        *z = (*z + step(1) - step(2)).clamp(-40, 40);
        *x = (*x - step(4) + step(8)).clamp(-20, 20);
        *y = (*y + step(64) - step(128)).clamp(-20, 20);
        self.turn = (self.turn + i32::from(input & 16 != 0)) % 4;
        self.colour = (self.colour + i32::from(input & 32 != 0)) % 4;
        self.wobble = (self.wobble + 1) % 8;
        self.ticks += 1;
    }

    fn words(self, input: u32) -> [i32; 8] {
        let [x, y, z] = self.camera;
        [
            input as i32,
            x,
            y,
            z,
            self.turn,
            self.colour,
            self.wobble,
            self.ticks,
        ]
    }

    /// The projected triangle in quarter pixels.
    pub fn triangle(&self) -> Triangle {
        let swing = if self.wobble < 4 {
            self.wobble
        } else {
            8 - self.wobble
        };
        let depth = 64 + 2 * swing - self.camera[2];
        [(-10, -8), (10, -8), (0, 12)].map(|(mut x, mut y)| {
            for _ in 0..self.turn {
                (x, y) = (y, -x);
            }
            // Integer division truncates toward zero, as in C.
            (
                i64::from(128 + (x - self.camera[0]) * 192 / depth),
                i64::from(128 - (y - self.camera[1]) * 192 / depth),
            )
        })
    }

    fn clear(&self) -> Rgba {
        [
            [0, 0, 0, 255],
            [0, 0, 128, 255],
            [0, 96, 0, 255],
            [64, 64, 64, 255],
        ][self.colour as usize]
    }

    /// Where `frame` contradicts this state, and how many pixels were ties.
    pub fn check_frame(&self, frame: &[u8]) -> (Option<String>, usize) {
        let triangle = self.triangle();
        let clear = self.clear();
        let mut ties = 0;
        if frame.len() != SIZE * SIZE * 4 {
            return (Some(format!("frame has {} bytes", frame.len())), 0);
        }
        for (n, &pixel) in frame.as_chunks::<4>().0.iter().enumerate() {
            let (x, y) = (n % SIZE, n / SIZE);
            let allowed: &[Rgba] = match coverage(&triangle, x, y) {
                Coverage::Inside => &[RED],
                Coverage::Outside => &[clear],
                Coverage::Edge => {
                    ties += 1;
                    &[RED, clear]
                }
            };
            if !allowed.contains(&pixel) {
                return (
                    Some(format!(
                        "pixel ({x}, {y}) is {pixel:?}, allowed {allowed:?}"
                    )),
                    ties,
                );
            }
        }
        (None, ties)
    }
}

/// A reproducible sequence of `length` inputs.
pub fn inputs(seed: u64, length: usize) -> Vec<u32> {
    let mut state = seed;
    (0..length)
        .map(|_| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            // Movement on most frames, turns and colour changes now and then.
            let bits = (state >> 33) as u32;
            (bits & 0x0f)
                | (bits & 0xc0)
                | if bits.is_multiple_of(5) { 16 } else { 0 }
                | if bits.is_multiple_of(11) { 32 } else { 0 }
        })
        .collect()
}

pub fn plan(values: &[u32]) -> PersistentInputs {
    PersistentInputs::new()
        .inputs(values.iter().copied())
        .stop()
}

pub fn application(backend: GraphicsBackend) -> ApplicationConfig {
    let mut config = ApplicationConfig::single("interactive.exe", GUEST.to_vec(), 0)
        .with_graphics_backend(backend);
    config.step_budget = 10_000_000;
    config
}

/// One completed or refused session.
pub struct Session {
    pub result: Result<PersistentReport, FirstFailure>,
    pub journal: Vec<i32>,
    pub open_handles: usize,
}

pub fn session(backend: GraphicsBackend, requests: PersistentInputs) -> Session {
    let prepared = PersistentSession::new_with_replay_clock(application(backend), requests);
    let (result, state) = match prepared {
        Ok(session) => {
            let state = session.state();
            (session.launch(), Some(state))
        }
        Err(failure) => (Err(failure), None),
    };
    let journal = state
        .as_ref()
        .and_then(|state| state.file_contents(JOURNAL))
        .map(|bytes| {
            bytes
                .as_chunks::<4>()
                .0
                .iter()
                .map(|&word| i32::from_le_bytes(word))
                .collect()
        })
        .unwrap_or_default();
    Session {
        result,
        journal,
        open_handles: state.map_or(0, |state| state.open_handle_count()),
    }
}

fn frames(session: &Session) -> &[PersistentFrame] {
    session
        .result
        .as_ref()
        .map_or(&[], |report| report.frames.as_slice())
}

fn gpu(backend: GraphicsBackend) -> (&'static str, GraphicsBackendId) {
    match backend {
        GraphicsBackend::Metal => ("metal", GraphicsBackendId::MetalNative),
        _ => ("reference", GraphicsBackendId::SoftwareReference),
    }
}

fn record(backend: GraphicsBackend, case: impl Into<String>, expected: String) -> Record {
    Record {
        milestone: "V6",
        fixture: FIXTURE.into(),
        case: case.into(),
        engine: "dbt".into(),
        runtime: format!("XTRE persistent session, {} backend", gpu(backend).0),
        gpu_backend: gpu(backend).0,
        expected,
        actual: String::new(),
        cleanup: String::new(),
        limitations: LIMITATIONS,
        failure: None,
        blocker: None,
    }
}

/// A session over `values` must journal the model's states and present a
/// matching frame for every input, then finish with nothing open.
pub fn check_session(
    backend: GraphicsBackend,
    case: &str,
    values: &[u32],
    session: &Session,
) -> Record {
    let mut record = record(
        backend,
        case,
        format!("{} frames matching the host model, exit 0", values.len()),
    );
    let mut model = Model::default();
    let mut journal = Vec::new();
    let mut ties = 0;
    let mut problem = None;
    for (n, &input) in values.iter().enumerate() {
        model.apply(input);
        journal.extend(model.words(input));
        let Some(frame) = frames(session).get(n) else {
            continue;
        };
        let (difference, frame_ties) = model.check_frame(&frame.rgba);
        ties += frame_ties;
        let shape = (frame.sequence, frame.width, frame.height, frame.draw_count);
        if problem.is_none() {
            problem = difference
                .map(|text| format!("frame {n}: {text}"))
                .or_else(|| {
                    (shape != (n as u64 + 1, 64, 64, 1) || frame.backend != Some(gpu(backend).1))
                        .then(|| format!("frame {n}: shape {shape:?}, backend {:?}", frame.backend))
                });
        }
    }
    let combined: Vec<u8> = frames(session)
        .iter()
        .flat_map(|frame| frame.rgba.clone())
        .collect();
    record.actual = format!(
        "{} frames, digest {}, {ties} tie pixels{}",
        frames(session).len(),
        digest(&combined),
        match &session.result {
            Ok(report) => format!(", exit {:?}", report.startup.exit_status),
            Err(failure) => format!(", {failure}"),
        }
    );
    record.cleanup = format!("open handles {}", session.open_handles);
    let wrong = |detail: String| Some(Failure::new(FailureClass::WrongResult, detail));
    record.failure = match &session.result {
        Err(failure) => wrong(failure.to_string()),
        Ok(report) if report.startup.exit_status != Some(0) => {
            wrong(format!("exit {:?}", report.startup.exit_status))
        }
        Ok(report) if report.frames.len() != values.len() => {
            wrong(format!("{} frames", report.frames.len()))
        }
        Ok(_) if problem.is_some() => wrong(problem.unwrap_or_default()),
        Ok(_) if session.journal != journal => wrong("journalled state differs".into()),
        Ok(_) => (session.open_handles != 0)
            .then(|| Failure::new(FailureClass::Leak, record.cleanup.clone())),
    };
    record
}

fn same(a: &Session, b: &Session) -> bool {
    a.result.is_ok() && frames(a) == frames(b) && a.journal == b.journal
}

fn compare(
    backend: GraphicsBackend,
    case: &str,
    expected: &str,
    holds: bool,
    actual: String,
) -> Record {
    let mut record = record(backend, case, expected.into());
    record.actual = actual;
    record.cleanup = "independent sessions".into();
    record.failure =
        (!holds).then(|| Failure::new(FailureClass::Divergence, record.actual.clone()));
    record
}

fn refused(
    backend: GraphicsBackend,
    case: &str,
    requests: PersistentInputs,
    phase: FailurePhase,
    needle: &str,
) -> Record {
    let mut record = record(
        backend,
        format!("refused/{case}"),
        format!("refused in {phase:?} mentioning {needle:?}"),
    );
    let session = session(backend, requests);
    record.actual = match &session.result {
        Ok(report) => format!("accepted with {} frames", report.frames.len()),
        Err(failure) => failure.to_string(),
    };
    record.cleanup = "session discarded".into();
    record.failure = match &session.result {
        Err(failure) if failure.phase == phase && failure.message.contains(needle) => None,
        _ => Some(Failure::new(
            FailureClass::WrongResult,
            record.actual.clone(),
        )),
    };
    record
}

/// The V6 suite on one backend.
pub fn run_backend(backend: GraphicsBackend) -> Vec<Record> {
    let first = inputs(0x5631_0001, FRAMES);
    let other = inputs(0x5631_0002, FRAMES);
    let run = |values: &[u32]| session(backend, plan(values));
    let a = run(&first);
    let b = run(&other);
    let replay = run(&first);
    // Two sessions at once, on separate host threads.
    let (concurrent_a, concurrent_b) = std::thread::scope(|scope| {
        let left = scope.spawn(|| run(&first));
        let right = scope.spawn(|| run(&other));
        (
            left.join().expect("session thread"),
            right.join().expect("session thread"),
        )
    });
    let differing = frames(&a)
        .iter()
        .zip(frames(&b))
        .filter(|(x, y)| x.rgba != y.rgba)
        .count();
    let mut records = vec![
        check_session(backend, "session/sequence-1", &first, &a),
        check_session(backend, "session/sequence-2", &other, &b),
        check_session(backend, "session/no-input", &[], &run(&[])),
        compare(
            backend,
            "replay",
            "identical frames and journal",
            same(&a, &replay),
            format!("{} and {} frames", frames(&a).len(), frames(&replay).len()),
        ),
        compare(
            backend,
            "different-inputs",
            "most frames differ between the two sequences",
            differing > FRAMES / 2,
            format!("{differing} of {FRAMES} frames differ"),
        ),
        compare(
            backend,
            "concurrent-isolation",
            "each concurrent session reproduces its solo run",
            same(&a, &concurrent_a) && same(&b, &concurrent_b),
            format!(
                "{} and {} frames",
                frames(&concurrent_a).len(),
                frames(&concurrent_b).len()
            ),
        ),
        refused(
            backend,
            "too-many-inputs",
            plan(&inputs(1, FRAMES + 1)),
            FailurePhase::Config,
            "limit of 64",
        ),
        refused(
            backend,
            "input-after-stop",
            PersistentInputs::new().stop().input(1),
            FailurePhase::Config,
            "after Stop",
        ),
        refused(
            backend,
            "missing-stop",
            PersistentInputs::new().input(1),
            FailurePhase::Execution,
            "",
        ),
        refused(
            backend,
            "present-without-draw",
            plan(&[1, NO_DRAW]),
            FailurePhase::Execution,
            "exactly one new",
        ),
        refused(
            backend,
            "handle-open-at-finish",
            plan(&[1, KEEP_HANDLE]),
            FailurePhase::Execution,
            "open runtime handles",
        ),
    ];
    records.push(check_session(
        backend,
        "session/after-refusals",
        &first,
        &run(&first),
    ));
    records
}

/// Run the same inputs through the `xenora-pe-session` supervisor and worker,
/// the second host of the shared protocol, and compare every frame digest.
pub fn check_pe_session(binary: &Path, backend: GraphicsBackend) -> Record {
    let values = inputs(0x5631_0001, FRAMES);
    let mut record = record(
        backend,
        "pe-session-agrees",
        "xenora-pe-session presents the same frames as XTRE".into(),
    );
    record.runtime = format!("xenora-pe-session, {} backend", gpu(backend).0);
    record.cleanup = "worker process exits".into();
    let compare = || -> Result<(usize, usize), String> {
        let guest = std::env::temp_dir().join(format!(
            "xenora-v6-{}-{}.exe",
            std::process::id(),
            gpu(backend).0
        ));
        std::fs::write(&guest, GUEST).map_err(|error| error.to_string())?;
        let script: String = values.iter().map(|value| format!("{value}\n")).collect();
        let input = guest.with_extension("txt");
        std::fs::write(&input, script).map_err(|error| error.to_string())?;
        // The child gets only the Metal validation settings. The supervisor's
        // own phase deadlines bound how long it can run.
        let output = Command::new(binary)
            .env_clear()
            .envs(
                std::env::vars_os().filter(|(name, _)| name.to_string_lossy().starts_with("MTL_")),
            )
            .args(["--experimental", "--deterministic-clock", "--pe"])
            .arg(&guest)
            .args(["--graphics-backend", gpu(backend).0])
            .args(["--max-steps", "10000000"])
            .stdin(Stdio::from(
                std::fs::File::open(&input).map_err(|error| error.to_string())?,
            ))
            .output();
        let _ = std::fs::remove_file(&guest);
        let _ = std::fs::remove_file(&input);
        let output = output.map_err(|error| format!("start {}: {error}", binary.display()))?;
        let text = String::from_utf8_lossy(&output.stdout);
        if !output.status.success() || !text.lines().any(|line| line == "done frames=64") {
            return Err(format!(
                "{}: {}",
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            ));
        }
        let reported: Vec<&str> = text
            .lines()
            .filter_map(|line| line.split_once(" sha256=").map(|(_, hash)| hash))
            .collect();
        let hosted = session(backend, plan(&values));
        let expected: Vec<String> = frames(&hosted)
            .iter()
            .map(|frame| {
                use sha2::{Digest, Sha256};
                format!("{:x}", Sha256::digest(&frame.rgba))
            })
            .collect();
        let matching = reported
            .iter()
            .zip(&expected)
            .filter(|(a, b)| **a == b.as_str())
            .count();
        Ok((matching, reported.len()))
    };
    match compare() {
        Ok((matching, total)) => {
            record.actual = format!("{matching} of {total} frame digests match");
            record.failure = (matching != FRAMES || total != FRAMES)
                .then(|| Failure::new(FailureClass::Divergence, record.actual.clone()));
        }
        Err(error) => record.failure = Some(Failure::new(FailureClass::Setup, error)),
    }
    record
}
