// SPDX-License-Identifier: GPL-3.0-or-later

//! V5: the original scene guest through XTRE and the guest graphics services.
//!
//! The guest in `fixtures/pe/acceptance-scene` runs under three runtime
//! configurations: the software reference, the Metal adapter XTRE installs,
//! and that adapter plus a textured adapter installed by this harness. The
//! last is not a shipped path; it isolates the guest command path and the
//! translated sampling shader from the adapter's missing textured renderer.

use xenora_xtre::{ApplicationConfig, GraphicsBackend, RuntimeSession, StartupReport};

use crate::raster::{self, A, B, FRAME_BYTES, Rgba};
use crate::record::{Blocker, Failure, FailureClass, Record, digest};

pub const GUEST: &[u8] =
    include_bytes!("../../../fixtures/pe/acceptance-scene/acceptance-scene.exe");
const FIXTURE: &str = "fixtures/pe/acceptance-scene/acceptance-scene.exe";
const EXPORT: &str = r"C:\scene.bin";
const LIMITATIONS: &str = "One 64x64 target, one triangle per draw, point sampling. Constant \
     buffers, depth, blending and compute are not reachable from a guest.";

const FRAMES: usize = 6;
const NEGATIVES: usize = 14;
const RECORD_BYTES: usize = 32 + FRAME_BYTES;
const HEADER_BYTES: usize = 20 + 4 * NEGATIVES;
const REPORT_BYTES: usize = HEADER_BYTES + FRAMES * RECORD_BYTES;

const S_OK: u32 = 0;
const E_FAIL: u32 = 0x8000_4005;
const E_INVALIDARG: u32 = 0x8007_0057;
const E_ACCESSDENIED: u32 = 0x8007_0005;
const RED: Rgba = [255, 0, 0, 255];

pub const ACCUMULATION_ISSUE: &str = "https://github.com/ranveersoni98/Xenora/issues/1612";
pub const TEXTURED_ISSUE: &str = "https://github.com/ranveersoni98/Xenora/issues/1613";
pub const DEVICE_ISSUE: &str = "https://github.com/ranveersoni98/Xenora/issues/1614";

/// The refused calls, with the HRESULT the guest graphics contract assigns.
/// `None` accepts any failure where the contract names no code.
const CONTROLS: [(&str, Option<u32>); NEGATIVES] = [
    ("invalid resource handle", Some(E_INVALIDARG)),
    ("65-pixel render target", None),
    ("unsupported texture format", None),
    ("linear sampler", Some(E_INVALIDARG)),
    ("unsupported index format", None),
    ("index past the vertex buffer", None),
    ("textured draw with a 16-byte stride", None),
    ("zero-length readback", Some(E_INVALIDARG)),
    ("readback past the resource", Some(E_INVALIDARG)),
    ("destroy a device with live objects", Some(E_ACCESSDENIED)),
    ("destroyed resource handle", Some(E_INVALIDARG)),
    ("execute a recording list", None),
    ("destroy a recording list", None),
    ("null fence value pointer", Some(E_INVALIDARG)),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Config {
    Reference,
    /// The adapter `xenora_xtre` and the CLI install, unchanged.
    MetalHosted,
    /// The hosted adapter plus this harness's textured adapter.
    MetalTextured,
}

impl Config {
    pub const fn runtime(self) -> &'static str {
        match self {
            Self::Reference => "XTRE, software reference",
            Self::MetalHosted => "XTRE, hosted Metal adapter",
            Self::MetalTextured => "XTRE, hosted Metal plus acceptance textured adapter",
        }
    }

    pub const fn gpu(self) -> &'static str {
        match self {
            Self::Reference => "reference",
            _ => "metal",
        }
    }
}

/// What the guest observed for one submitted frame.
#[derive(Clone, Debug)]
pub struct Frame {
    pub execute: u32,
    pub signal: u32,
    pub completed: u32,
    pub backend: u32,
    pub extent: [u32; 2],
    pub draws: u32,
    pub readback: u32,
    pub pixels: Vec<u8>,
}

/// The guest's exported report.
#[derive(Clone, Debug)]
pub struct Scene {
    pub setup_failures: u32,
    pub cleanup_failures: u32,
    pub negatives: Vec<u32>,
    pub frames: Vec<Frame>,
}

fn parse(bytes: &[u8]) -> Result<Scene, String> {
    if bytes.len() != REPORT_BYTES {
        return Err(format!("export has {} bytes", bytes.len()));
    }
    let word = |at: usize| u32::from_le_bytes(bytes[at..at + 4].try_into().expect("four bytes"));
    if word(0) != 0x3143_5358 || word(4) as usize != FRAMES || word(8) as usize != NEGATIVES {
        return Err("export header does not match the scene contract".into());
    }
    let frames = (0..FRAMES)
        .map(|n| {
            let at = HEADER_BYTES + n * RECORD_BYTES;
            Frame {
                execute: word(at),
                signal: word(at + 4),
                completed: word(at + 8),
                backend: word(at + 12),
                extent: [word(at + 16), word(at + 20)],
                draws: word(at + 24),
                readback: word(at + 28),
                pixels: bytes[at + 32..at + RECORD_BYTES].to_vec(),
            }
        })
        .collect();
    Ok(Scene {
        setup_failures: word(12),
        cleanup_failures: word(16),
        negatives: (0..NEGATIVES).map(|n| word(20 + 4 * n)).collect(),
        frames,
    })
}

/// One run of the scene guest.
pub struct Outcome {
    pub report: StartupReport,
    pub scene: Scene,
}

/// Install a textured adapter on a Metal session, using the public Metal
/// texture, sampler and draw interfaces and the translated gfx1030 stages.
#[cfg(target_os = "macos")]
fn install_textured(state: &xenora_loader::ServicesState) -> Result<(), String> {
    use std::sync::Arc;
    use xenora_loader::graphics::GraphicsError;
    use xenora_metal::NativeCompute;
    use xenora_metal::sampler::MetalSampler;
    use xenora_metal::texture_pipeline::{MetalRgba8Texture, Rgba8MipLevel, Rgba8TextureDesc};

    let msl = sampling_shader()?;
    let gpu = Arc::new(NativeCompute::new().map_err(|error| error.to_string())?);
    let mut graphics = state
        .graphics
        .lock()
        .map_err(|_| "the graphics context is poisoned")?;
    graphics.set_metal_textured_backend(move |draw| {
        let error =
            |error: xenora_metal::MetalError| GraphicsError::BackendError(error.to_string());
        let sampler = MetalSampler::new(gpu.device(), xenora_texture::SamplerDesc::nearest_clamp())
            .map_err(error)?;
        let (width, height) = (draw.texture.width as usize, draw.texture.height as usize);
        let description = Rgba8TextureDesc::new(width, height, 1).map_err(error)?;
        let level = Rgba8MipLevel::new_packed(0, width, height, draw.texture.bytes);
        let texture =
            MetalRgba8Texture::upload(gpu.device(), description, &[level]).map_err(error)?;
        gpu.render_rgba8_sampled(
            &msl,
            [
                xenora_shader::VERTEX_ENTRY_POINT,
                xenora_shader::PIXEL_ENTRY_POINT,
            ],
            &draw.positions,
            &draw.texcoords,
            [draw.viewport.0, draw.viewport.1],
            draw.clear_color,
            Some((&texture, &sampler)),
        )
        .map_err(error)
    });
    Ok(())
}

#[cfg(not(target_os = "macos"))]
fn install_textured(_: &xenora_loader::ServicesState) -> Result<(), String> {
    Err("native Metal needs macOS".into())
}

/// The translated gfx1030 pair: the varying vertex stage, and a pixel stage
/// that interpolates parameter 0 and runs `image_sample_lz`. The pixel bytes
/// are those of the Metal crate's translated sampling test.
pub fn sampling_shader() -> Result<String, String> {
    let pixel: &[u8] = &[
        0x00, 0x00, 0x08, 0xc8, 0x01, 0x00, 0x09, 0xc8, 0x00, 0x01, 0x0c, 0xc8, 0x01, 0x01, 0x0d,
        0xc8, 0x08, 0x0f, 0x9c, 0xf0, 0x02, 0x04, 0x40, 0x00, 0x0f, 0x18, 0x00, 0xf8, 0x04, 0x05,
        0x06, 0x07, 0x00, 0x00, 0x81, 0xbf,
    ];
    xenora_shader::compile_graphics(
        xenora_shader::Architecture::Gfx1030,
        include_bytes!("../../../fixtures/rdna2/x9-varying-vs.bin"),
        pixel,
    )
    .map(|shader| shader.msl)
    .map_err(|error| format!("translate the sampling stages: {error}"))
}

/// Launch the scene guest in a fresh XTRE session.
pub fn launch(config: Config) -> Result<Outcome, String> {
    let backend = match config {
        Config::Reference => GraphicsBackend::Reference,
        _ => GraphicsBackend::Metal,
    };
    let mut application = ApplicationConfig::single("acceptance-scene.exe", GUEST.to_vec(), 0)
        .with_graphics_backend(backend);
    application.step_budget = 10_000_000;
    let session = RuntimeSession::new(application).map_err(|failure| failure.to_string())?;
    let state = session.state();
    if config == Config::MetalTextured {
        install_textured(&state)?;
    }
    let report = session.launch().map_err(|failure| failure.to_string())?;
    let bytes = state
        .file_contents(EXPORT)
        .ok_or("the guest exported nothing")?;
    Ok(Outcome {
        report,
        scene: parse(&bytes)?,
    })
}

/// The pixels D3D12 semantics require for each frame.
pub fn expected_frames() -> [Vec<u8>; FRAMES] {
    let first = raster::flat(&A, RED, [10, 20, 30, 255]);
    [
        first.clone(),
        raster::flat(&B, RED, [0, 64, 0, 255]),
        raster::textured(&A, raster::guest_texel, [32, 32, 32, 255]),
        raster::textured(&B, raster::guest_texel, [64, 0, 64, 255]),
        raster::paint([0, 0, 0, 255], |x, y| {
            (raster::covers(&A, x, y) || raster::covers(&B, x, y)).then_some(RED)
        }),
        first,
    ]
}

const FRAME_NAMES: [&str; FRAMES] = [
    "flat",
    "flat-indexed16",
    "textured",
    "textured-indexed32",
    "two-draws",
    "flat-after-refusals",
];

/// The tracked blocker that predicts a frame's failure on `config`.
fn blocker(config: Config, frame: usize) -> Option<Blocker> {
    match (config, frame) {
        (Config::MetalHosted, 2 | 3) => Some(Blocker {
            issue: TEXTURED_ISSUE,
            class: FailureClass::UnsupportedContract,
            signature: "execute returned 0x80004005",
        }),
        (_, 4) => Some(Blocker {
            issue: ACCUMULATION_ISSUE,
            class: FailureClass::WrongResult,
            signature: "only the last draw is visible",
        }),
        _ => None,
    }
}

fn frame_failure(config: Config, n: usize, frame: &Frame, expected: &[u8]) -> Option<Failure> {
    let wrong = |what: String| Some(Failure::new(FailureClass::WrongResult, what));
    if frame.signal != S_OK || frame.completed != n as u32 + 1 {
        return wrong(format!(
            "fence signal {:#x}, completed {}",
            frame.signal, frame.completed
        ));
    }
    if frame.execute != S_OK {
        let class = if frame.execute == E_FAIL {
            FailureClass::UnsupportedContract
        } else {
            FailureClass::WrongResult
        };
        return Some(Failure::new(
            class,
            format!("execute returned {:#010x}", frame.execute),
        ));
    }
    let backend = u32::from(config != Config::Reference);
    let draws = if n == 4 { 2 } else { 1 };
    if (frame.backend, frame.extent, frame.draws) != (backend, [64, 64], draws) {
        return wrong(format!(
            "frame info backend {} extent {:?} draws {}",
            frame.backend, frame.extent, frame.draws
        ));
    }
    if frame.readback != S_OK {
        return wrong(format!("readback returned {:#010x}", frame.readback));
    }
    let detail = raster::difference(&frame.pixels, expected, 0)?;
    // Name the known defect only when the frame is exactly what it produces.
    if n == 4 && frame.pixels == raster::flat(&B, RED, [0, 0, 0, 255]) {
        return wrong(format!("only the last draw is visible: {detail}"));
    }
    wrong(detail)
}

fn record(config: Config, case: String, expected: String) -> Record {
    Record {
        milestone: "V5",
        fixture: FIXTURE.into(),
        case,
        engine: "dbt".into(),
        runtime: config.runtime().into(),
        gpu_backend: config.gpu(),
        expected,
        actual: String::new(),
        cleanup: String::new(),
        limitations: LIMITATIONS,
        failure: None,
        blocker: None,
    }
}

/// Records for one configuration: every frame, every refused call and the
/// session's cleanup.
pub fn check(config: Config, outcome: &Outcome, expected: &[Vec<u8>]) -> Vec<Record> {
    let Outcome { report, scene } = outcome;
    let cleanup = format!(
        "guest destroy failure bits {:#x}, open handles {}, exit {:?}",
        scene.cleanup_failures, report.open_handles, report.exit_status
    );
    let mut records = Vec::new();
    for (n, (frame, expected)) in scene.frames.iter().zip(expected).enumerate() {
        let mut record = record(
            config,
            format!("frame/{}", FRAME_NAMES[n]),
            format!("64x64 frame {}", digest(expected)),
        );
        record.actual = format!(
            "execute {:#010x}, frame {}",
            frame.execute,
            digest(&frame.pixels)
        );
        record.cleanup = cleanup.clone();
        record.failure = frame_failure(config, n, frame, expected);
        record.blocker = blocker(config, n);
        records.push(record);
    }
    for (&(name, code), &actual) in CONTROLS.iter().zip(&scene.negatives) {
        let expected = code.map_or("a failure HRESULT".into(), |code| format!("{code:#010x}"));
        let mut record = record(config, format!("refused/{name}"), expected);
        record.actual = format!("{actual:#010x}");
        record.cleanup = cleanup.clone();
        let refused = code.map_or(actual >= 0x8000_0000, |code| actual == code);
        record.failure = (!refused).then(|| {
            Failure::new(
                FailureClass::WrongResult,
                format!("returned {actual:#010x}"),
            )
        });
        records.push(record);
    }
    let mut session = record(
        config,
        "session".into(),
        "exit 0, every setup and destroy call S_OK, no open handles".into(),
    );
    session.actual = format!("setup failures {}", scene.setup_failures);
    session.cleanup = cleanup;
    session.failure = if report.exit_status != Some(0) || scene.setup_failures != 0 {
        Some(Failure::new(
            FailureClass::WrongResult,
            format!(
                "exit {:?}, {} setup calls failed",
                report.exit_status, scene.setup_failures
            ),
        ))
    } else {
        (report.open_handles != 0 || scene.cleanup_failures != 0)
            .then(|| Failure::new(FailureClass::Leak, session.cleanup.clone()))
    };
    // Bit 12 is XenoraDestroyDevice of the device that owns a descriptor heap
    // and a root signature, for which no destroy export exists. Every other
    // destroy, including a plain device, must still succeed.
    session.blocker = Some(Blocker {
        issue: DEVICE_ISSUE,
        class: FailureClass::Leak,
        signature: "failure bits 0x1000, open handles 0,",
    });
    records.push(session);
    records
}

/// Run one configuration twice. The second run must repeat the first exactly.
pub fn run_config(config: Config) -> Vec<Record> {
    let mut replay = record(
        config,
        "replay".into(),
        "a fresh session reproduces every pixel".into(),
    );
    let (first, second) = match (launch(config), launch(config)) {
        (Ok(first), Ok(second)) => (first, second),
        (Err(error), _) | (_, Err(error)) => {
            replay.case = "launch".into();
            replay.failure = Some(Failure::new(FailureClass::Setup, error));
            return vec![replay];
        }
    };
    let mut records = check(config, &first, &expected_frames());
    let pixels = |outcome: &Outcome| -> Vec<u8> {
        outcome
            .scene
            .frames
            .iter()
            .flat_map(|frame| frame.pixels.clone())
            .collect()
    };
    let (a, b) = (pixels(&first), pixels(&second));
    replay.actual = format!("digests {} and {}", digest(&a), digest(&b));
    replay.cleanup = "two independent sessions".into();
    replay.failure = (a != b || first.scene.negatives != second.scene.negatives)
        .then(|| Failure::new(FailureClass::Divergence, "runs differ"));
    records.push(replay);
    records
}
