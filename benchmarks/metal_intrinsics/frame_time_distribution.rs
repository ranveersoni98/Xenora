// SPDX-License-Identifier: GPL-3.0-or-later

//! Reproducible CPU frame-time distribution for one representative multi-pass
//! frame, with the GPU half documented but not executed.
//!
//! This is a dependency-free Rust program: it needs only `rustc`, no cargo
//! build, no Metal device and no GPU submission. It mirrors the workload of
//! [`benchmarks/benches/frame_multipass.rs`] (a 64-instance shadow pass, a
//! shadowed ground pass plus instanced cubes, and a full-screen composite that
//! is read back) and measures the CPU side of a frame: building the command
//! list and encoding it into a command buffer.
//!
//! # Determinism
//!
//! Every parameter is fixed and no randomness is used, so each repetition
//! produces byte-identical command streams. The FNV-1a checksum of the encoded
//! stream is asserted constant over all samples; a mismatch rejects the run.
//! What the distribution measures is therefore timing noise, not workload
//! variation.
//!
//! # What is measured
//!
//! Each sample is the mean over `--reps` repetitions of one frame, split into:
//!
//! * `build` - allocating and filling the op list (geometry, instances,
//!   constant buffers, textures).
//! * `encode` - validating and serialising that op list into a command buffer.
//! * `total` - `build + encode`.
//!
//! After `--warmup` untimed samples, `--samples` samples are timed. For each
//! metric the minimum, median, p95, p99, maximum, mean and standard deviation
//! are printed, followed by an equal-width histogram of the total. `--csv`
//! appends one machine-readable line per sample.
//!
//! # GPU half (NOT run here)
//!
//! GPU frame time needs the native Metal backend and a real device. It is
//! deliberately not measured by this program. On a machine with Apple Silicon
//! macOS, and only when no other GPU job is in flight, the existing benchmark
//! already reports GPU wall time and GPU timestamps:
//!
//! ```sh
//! MTL_DEBUG_LAYER=0 MTL_SHADER_VALIDATION=0 \
//!     cargo bench -p xenora-benchmarks --bench frame_multipass
//! ```
//!
//! Passing `--gpu` here prints that instruction and exits without touching a
//! device.
//!
//! # Exact commands for the CPU half
//!
//! ```sh
//! rustc --edition 2024 -O benchmarks/metal_intrinsics/frame_time_distribution.rs \
//!     -o /private/var/folders/88/c0kjkf0x5pv7r65q0_0hh04r0000gn/T/opencode/frame_time_distribution
//! /private/var/folders/88/c0kjkf0x5pv7r65q0_0hh04r0000gn/T/opencode/frame_time_distribution \
//!     --warmup 10 --samples 200 --reps 200
//! ```
//!
//! Numbers are comparable only on an idle machine with the same optimisation
//! level. Read the distribution, not a single best-of value.

use std::hint::black_box;
use std::time::Instant;

const SHADOW: u64 = 1;
const SCENE: u64 = 2;
const DEPTH: u64 = 3;
const SCREEN: u64 = 4;
const CHECKER: u64 = 5;

const SHADOW_EXTENT: u32 = 512;
const SCENE_SIZE: (u32, u32) = (640, 360);
const SCREEN_SIZE: (u32, u32) = (1280, 720);
const CUBES: u32 = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Program {
    Color,
    Shadowed,
    Textured,
}

#[derive(Debug, Clone, Copy)]
struct Viewport {
    width: f32,
    height: f32,
}

#[derive(Debug, Clone)]
struct Draw {
    program: Program,
    color: Option<u32>,
    depth: bool,
    viewport: Viewport,
    vertices: Vec<[f32; 8]>,
    vertex_constants: [f32; 16],
    pixel_constants: [f32; 8],
    instances: Vec<[f32; 8]>,
    instance_count: u32,
    texture: Option<u64>,
    occluders: Option<u64>,
}

#[derive(Debug, Clone)]
enum Op {
    UploadTexture {
        id: u64,
        bytes: Vec<u8>,
    },
    ClearColor {
        id: u64,
        color: [f32; 4],
    },
    ClearDepth {
        id: u64,
        depth: f32,
    },
    RenderPass {
        color: Option<u64>,
        depth: Option<u64>,
        draws: Vec<Draw>,
    },
    ReadTexture {
        id: u64,
        level: u32,
    },
}

/// Extent of a texture identity, used for the same bounds checks a backend does.
fn texture_size(id: u64) -> Result<(u32, u32), &'static str> {
    match id {
        SHADOW => Ok((SHADOW_EXTENT, SHADOW_EXTENT)),
        SCENE | DEPTH => Ok(SCENE_SIZE),
        SCREEN => Ok(SCREEN_SIZE),
        CHECKER => Ok((8, 8)),
        _ => Err("unknown texture identity"),
    }
}

const CAMERA: [f32; 16] = [
    1.206_285_1,
    0.0,
    0.0,
    0.0,
    0.0,
    1.890_339_9,
    1.012_682_1,
    -0.472_585,
    0.0,
    -0.480_225_2,
    0.896_420_3,
    7.687_368,
    0.0,
    -0.472_221_4,
    0.881_48,
    8.059_245,
];
const LIGHT: [f32; 16] = [
    0.2, 0.0, 0.0, 0.0, 0.0, 0.0, 0.2, 0.0, 0.0, -0.125, 0.0, 0.5, 0.0, 0.0, 0.0, 1.0,
];
const IDENTITY: [f32; 16] = [
    1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0,
];

fn constants(matrix: [f32; 16]) -> [f32; 16] {
    let mut values = matrix;
    values[12..16].copy_from_slice(&LIGHT[0..4]);
    values
}

fn quad(corners: [[f32; 3]; 4], colour: [f32; 4]) -> Vec<[f32; 8]> {
    [0, 1, 2, 0, 2, 3]
        .map(|index| {
            let [x, y, z] = corners[index];
            [x, y, z, 1.0, colour[0], colour[1], colour[2], colour[3]]
        })
        .to_vec()
}

/// The six faces of a unit cube, clockwise from outside.
fn cube() -> Vec<[f32; 8]> {
    let p = |x: f32, y: f32, z: f32| [x, y, z];
    let faces = [
        [
            p(1., 1., -1.),
            p(1., 1., 1.),
            p(1., -1., 1.),
            p(1., -1., -1.),
        ],
        [
            p(-1., 1., 1.),
            p(-1., 1., -1.),
            p(-1., -1., -1.),
            p(-1., -1., 1.),
        ],
        [
            p(-1., 1., 1.),
            p(1., 1., 1.),
            p(1., 1., -1.),
            p(-1., 1., -1.),
        ],
        [
            p(-1., -1., -1.),
            p(1., -1., -1.),
            p(1., -1., 1.),
            p(-1., -1., 1.),
        ],
        [
            p(1., 1., 1.),
            p(-1., 1., 1.),
            p(-1., -1., 1.),
            p(1., -1., 1.),
        ],
        [
            p(-1., 1., -1.),
            p(1., 1., -1.),
            p(1., -1., -1.),
            p(-1., -1., -1.),
        ],
    ];
    faces
        .into_iter()
        .enumerate()
        .flat_map(|(index, corners)| {
            let shade = 0.35 + index as f32 * 0.1;
            quad(corners, [shade, 1.0 - shade, 0.5, 1.0])
        })
        .collect()
}

fn instances() -> Vec<[f32; 8]> {
    let side = (CUBES as f32).sqrt().ceil() as usize;
    (0..CUBES as usize)
        .map(|index| {
            let (column, row) = ((index % side) as f32, (index / side) as f32);
            [
                column - side as f32 * 0.5,
                0.3 + (index % 5) as f32 * 0.12,
                row - side as f32 * 0.5,
                0.22,
                1.0,
                1.0,
                1.0,
                1.0,
            ]
        })
        .chain([[0.0, 0.0, 0.0, 1.0, 1.0, 1.0, 1.0, 1.0]])
        .collect()
}

fn draw(
    program: Program,
    color: Option<u32>,
    depth: bool,
    size: (f32, f32),
    vertices: &[[f32; 8]],
) -> Draw {
    Draw {
        program,
        color,
        depth,
        viewport: Viewport {
            width: size.0,
            height: size.1,
        },
        vertices: vertices.to_vec(),
        vertex_constants: constants(CAMERA),
        pixel_constants: [1.0, 1.0, 1.0, 1.0, 0.0, 0.01, 0.5, 0.0],
        instances: Vec::new(),
        instance_count: 1,
        texture: None,
        occluders: None,
    }
}

fn cubes(mut call: Draw) -> Draw {
    call.instances = instances();
    call.instance_count = CUBES;
    call
}

/// Build the fixed frame. Every call returns an identical op list.
fn build_frame() -> Vec<Op> {
    let mesh = cube();
    let mut shadow = cubes(draw(
        Program::Color,
        None,
        true,
        (SHADOW_EXTENT as f32, SHADOW_EXTENT as f32),
        &mesh,
    ));
    shadow.vertex_constants = constants(LIGHT);

    let ground_corners = [[-5., 0., 5.], [5., 0., 5.], [5., 0., -5.], [-5., 0., -5.]];
    let mut ground_vertices = quad(ground_corners, [0.0; 4]);
    for vertex in &mut ground_vertices {
        vertex[4] = (vertex[0] + 5.0) / 10.0;
        vertex[5] = (vertex[2] + 5.0) / 10.0;
    }
    let scene = (SCENE_SIZE.0 as f32, SCENE_SIZE.1 as f32);
    let mut ground = draw(Program::Shadowed, Some(1), true, scene, &ground_vertices);
    ground.texture = Some(CHECKER);
    ground.occluders = Some(SHADOW);
    let solid = cubes(draw(Program::Color, Some(1), true, scene, &mesh));

    let mut screen_vertices = quad(
        [
            [-1., 1., 0.5],
            [1., 1., 0.5],
            [1., -1., 0.5],
            [-1., -1., 0.5],
        ],
        [0.0; 4],
    );
    for vertex in &mut screen_vertices {
        vertex[4] = (vertex[0] + 1.0) * 0.5;
        vertex[5] = (1.0 - vertex[1]) * 0.5;
    }
    let mut composite = draw(
        Program::Textured,
        Some(1),
        false,
        (SCREEN_SIZE.0 as f32, SCREEN_SIZE.1 as f32),
        &screen_vertices,
    );
    composite.vertex_constants = constants(IDENTITY);
    composite.texture = Some(SCENE);

    let checker: Vec<u8> = (0..64)
        .flat_map(|index| {
            if (index % 8 + index / 8) % 2 == 0 {
                [230, 230, 230, 255]
            } else {
                [60, 60, 60, 255]
            }
        })
        .collect();

    vec![
        Op::UploadTexture {
            id: CHECKER,
            bytes: checker,
        },
        Op::ClearDepth {
            id: SHADOW,
            depth: 1.0,
        },
        Op::RenderPass {
            color: None,
            depth: Some(SHADOW),
            draws: vec![shadow],
        },
        Op::ClearColor {
            id: SCENE,
            color: [0.1, 0.2, 0.3, 1.0],
        },
        Op::ClearDepth {
            id: DEPTH,
            depth: 1.0,
        },
        Op::RenderPass {
            color: Some(SCENE),
            depth: Some(DEPTH),
            draws: vec![ground, solid],
        },
        Op::RenderPass {
            color: Some(SCREEN),
            depth: None,
            draws: vec![composite],
        },
        Op::ReadTexture {
            id: SCREEN,
            level: 0,
        },
    ]
}

/// A command-buffer writer. Capacity is reused between repetitions.
struct Encoder {
    bytes: Vec<u8>,
}

impl Encoder {
    fn with_capacity(capacity: usize) -> Self {
        Self {
            bytes: Vec::with_capacity(capacity),
        }
    }

    fn clear(&mut self) {
        self.bytes.clear();
    }

    fn u32(&mut self, value: u32) {
        self.bytes.extend_from_slice(&value.to_le_bytes());
    }

    fn f32(&mut self, value: f32) {
        self.bytes.extend_from_slice(&value.to_le_bytes());
    }

    fn f32s(&mut self, values: &[f32]) {
        for value in values {
            self.f32(*value);
        }
    }

    fn raw(&mut self, bytes: &[u8]) {
        self.bytes.extend_from_slice(bytes);
    }

    fn identity(&mut self, id: Option<u64>) {
        self.u32(id.map_or(u32::MAX, |id| id as u32));
    }
}

/// FNV-1a over the encoded command buffer.
fn checksum(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100_0000_01b3);
    }
    hash
}

fn encode_draw(draw: &Draw, encoder: &mut Encoder) -> Result<(), &'static str> {
    encoder.u32(match draw.program {
        Program::Color => 0,
        Program::Shadowed => 1,
        Program::Textured => 2,
    });
    encoder.u32(draw.color.unwrap_or(u32::MAX));
    encoder.u32(u32::from(draw.depth as u8));
    encoder.f32(draw.viewport.width);
    encoder.f32(draw.viewport.height);

    if draw.vertices.is_empty() {
        return Err("empty vertex stream");
    }
    encoder.u32(draw.vertices.len() as u32);
    for vertex in &draw.vertices {
        if !vertex.iter().all(|value| value.is_finite()) {
            return Err("non-finite vertex");
        }
        encoder.f32s(vertex);
    }

    if draw.instances.is_empty() {
        if draw.instance_count > 1 {
            return Err("instance count without an instance stream");
        }
    } else if draw.instance_count as usize > draw.instances.len() {
        return Err("instance count exceeds the instance stream");
    }
    encoder.u32(draw.instances.len() as u32);
    for instance in &draw.instances {
        encoder.f32s(instance);
    }
    encoder.u32(draw.instance_count);
    encoder.f32s(&draw.vertex_constants);
    encoder.f32s(&draw.pixel_constants);
    encoder.identity(draw.texture);
    encoder.identity(draw.occluders);
    if let Some(id) = draw.texture {
        texture_size(id)?;
    }
    if let Some(id) = draw.occluders {
        texture_size(id)?;
    }
    Ok(())
}

/// Validate and serialise one op list. Returns the checksum of the stream.
fn encode(ops: &[Op], encoder: &mut Encoder) -> Result<u64, &'static str> {
    encoder.clear();
    for op in ops {
        match op {
            Op::UploadTexture { id, bytes } => {
                let (width, height) = texture_size(*id)?;
                if bytes.len() != (width * height * 4) as usize {
                    return Err("upload length does not match the texture");
                }
                encoder.u32(1);
                encoder.u32(*id as u32);
                encoder.u32(bytes.len() as u32);
                encoder.raw(bytes);
            }
            Op::ClearColor { id, color } => {
                texture_size(*id)?;
                encoder.u32(2);
                encoder.u32(*id as u32);
                encoder.f32s(color);
            }
            Op::ClearDepth { id, depth } => {
                texture_size(*id)?;
                encoder.u32(3);
                encoder.u32(*id as u32);
                encoder.f32(*depth);
            }
            Op::RenderPass {
                color,
                depth,
                draws,
            } => {
                if color.is_none() && depth.is_none() {
                    return Err("render pass without a target");
                }
                for id in color.iter().chain(depth.iter()) {
                    texture_size(*id)?;
                }
                encoder.u32(4);
                encoder.identity(*color);
                encoder.identity(*depth);
                encoder.u32(draws.len() as u32);
                for draw in draws {
                    encode_draw(draw, encoder)?;
                }
            }
            Op::ReadTexture { id, level } => {
                texture_size(*id)?;
                if *level != 0 {
                    return Err("read level out of range");
                }
                encoder.u32(5);
                encoder.u32(*id as u32);
                encoder.u32(*level);
            }
        }
    }
    Ok(checksum(&encoder.bytes))
}

#[derive(Debug, Clone, Copy)]
struct Sample {
    build_us: f64,
    encode_us: f64,
    total_us: f64,
    checksum: u64,
}

struct Config {
    warmup: usize,
    samples: usize,
    bins: usize,
    reps: usize,
    csv: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            warmup: 10,
            samples: 200,
            bins: 16,
            reps: 200,
            csv: false,
        }
    }
}

fn parse_count(text: &str) -> Result<usize, String> {
    text.parse()
        .map_err(|_| format!("expected a non-negative integer, got {text}"))
}

impl Config {
    fn parse() -> Result<Self, String> {
        let mut config = Self::default();
        let mut arguments = std::env::args().skip(1);
        while let Some(argument) = arguments.next() {
            match argument.as_str() {
                "--warmup" => {
                    config.warmup = parse_count(
                        &arguments
                            .next()
                            .ok_or_else(|| format!("{argument} needs a value"))?,
                    )?
                }
                "--samples" => {
                    config.samples = parse_count(
                        &arguments
                            .next()
                            .ok_or_else(|| format!("{argument} needs a value"))?,
                    )?
                }
                "--bins" => {
                    config.bins = parse_count(
                        &arguments
                            .next()
                            .ok_or_else(|| format!("{argument} needs a value"))?,
                    )?
                }
                "--reps" => {
                    config.reps = parse_count(
                        &arguments
                            .next()
                            .ok_or_else(|| format!("{argument} needs a value"))?,
                    )?
                }
                "--csv" => config.csv = true,
                "--gpu" => {
                    eprintln!(
                        "GPU timing is not measured by this CPU-only harness.\n\
                         Run it on Apple Silicon macOS, with no other GPU job in flight:\n\
                         \n  MTL_DEBUG_LAYER=0 MTL_SHADER_VALIDATION=0 \\\n      cargo bench -p xenora-benchmarks --bench frame_multipass\n"
                    );
                    std::process::exit(2);
                }
                "--help" | "-h" => {
                    println!(
                        "usage: frame_time_distribution [--warmup N] [--samples N] \
                         [--bins N] [--reps N] [--csv] [--gpu]"
                    );
                    std::process::exit(0);
                }
                other => return Err(format!("unknown argument {other}")),
            }
        }
        if config.samples == 0 {
            return Err("--samples must be at least 1".into());
        }
        if config.bins == 0 {
            return Err("--bins must be at least 1".into());
        }
        if config.reps == 0 {
            return Err("--reps must be at least 1".into());
        }
        Ok(config)
    }
}

fn measure(config: &Config) -> Vec<Sample> {
    let mut encoder = Encoder::with_capacity(64 * 1024);
    let mut sample = || {
        let mut build_ns = 0u128;
        let mut encode_ns = 0u128;
        let mut last = 0u64;
        for _ in 0..config.reps {
            let started = Instant::now();
            let ops = build_frame();
            let built = started.elapsed();
            let encoding = Instant::now();
            last = encode(&ops, &mut encoder).expect("the fixed frame is valid");
            encode_ns += encoding.elapsed().as_nanos();
            build_ns += built.as_nanos();
            black_box(&encoder.bytes);
        }
        let reps = config.reps as f64;
        Sample {
            build_us: build_ns as f64 / 1000.0 / reps,
            encode_us: encode_ns as f64 / 1000.0 / reps,
            total_us: (build_ns + encode_ns) as f64 / 1000.0 / reps,
            checksum: last,
        }
    };

    for _ in 0..config.warmup {
        sample();
    }
    (0..config.samples).map(|_| sample()).collect()
}

/// Linear-interpolated quantile of an already sorted slice.
fn quantile(sorted: &[f64], q: f64) -> f64 {
    if sorted.len() == 1 {
        return sorted[0];
    }
    let position = (sorted.len() - 1) as f64 * q;
    let lower = position.floor() as usize;
    let upper = position.ceil() as usize;
    let weight = position - lower as f64;
    sorted[lower] * (1.0 - weight) + sorted[upper] * weight
}

fn metric(samples: &[Sample], field: fn(&Sample) -> f64) -> Vec<f64> {
    let mut values: Vec<f64> = samples.iter().map(field).collect();
    values.sort_by(f64::total_cmp);
    values
}

fn report(config: &Config, samples: &[Sample]) {
    assert!(!samples.is_empty(), "no samples");
    let expected = samples[0].checksum;
    for sample in samples {
        assert_eq!(
            sample.checksum, expected,
            "the encoded frame changed between samples; the run is not deterministic"
        );
    }

    println!(
        "cpu frame encode: warm-up {}; measured {}; repetitions per sample {}; \
         shadow {}x{} scene {}x{} screen {}x{} cubes {}",
        config.warmup,
        samples.len(),
        config.reps,
        SHADOW_EXTENT,
        SHADOW_EXTENT,
        SCENE_SIZE.0,
        SCENE_SIZE.1,
        SCREEN_SIZE.0,
        SCREEN_SIZE.1,
        CUBES,
    );
    println!(
        "times are microseconds per frame; gpu time is not measured by this harness"
    );
    println!(
        "{:<9} {:>10} {:>10} {:>10} {:>10} {:>10} {:>10} {:>10}",
        "metric", "min", "median", "p95", "p99", "max", "mean", "sd"
    );
    let fields: [(&str, fn(&Sample) -> f64); 3] = [
        ("build", |sample| sample.build_us),
        ("encode", |sample| sample.encode_us),
        ("total", |sample| sample.total_us),
    ];
    for (name, field) in fields {
        let values = metric(samples, field);
        let count = values.len() as f64;
        let mean = values.iter().sum::<f64>() / count;
        let variance = values
            .iter()
            .map(|value| (value - mean).powi(2))
            .sum::<f64>()
            / count;
        println!(
            "{:<9} {:>10.3} {:>10.3} {:>10.3} {:>10.3} {:>10.3} {:>10.3} {:>10.3}",
            name,
            values[0],
            quantile(&values, 0.5),
            quantile(&values, 0.95),
            quantile(&values, 0.99),
            values[values.len() - 1],
            mean,
            variance.sqrt(),
        );
    }

    let totals = metric(samples, |sample| sample.total_us);
    let low = totals[0];
    let high = totals[totals.len() - 1];
    let width = if high > low {
        (high - low) / config.bins as f64
    } else {
        1.0
    };
    let mut counts = vec![0usize; config.bins];
    for value in &totals {
        let index = (((value - low) / width) as usize).min(config.bins - 1);
        counts[index] += 1;
    }
    let peak = counts.iter().copied().max().unwrap_or(1).max(1);
    println!();
    println!(
        "histogram total ({} bins, {:.4} us wide):",
        config.bins, width
    );
    for (index, count) in counts.iter().enumerate() {
        let start = low + width * index as f64;
        let bar = "#".repeat(count * 40 / peak);
        println!("[{start:>10.3}, {:>10.3}) {count:>5} {bar}", start + width);
    }
    println!(
        "checksum {expected:#018x} stable over {} samples",
        samples.len()
    );

    if config.csv {
        println!();
        println!("sample,build_us,encode_us,total_us,checksum");
        for (index, sample) in samples.iter().enumerate() {
            println!(
                "{index},{:.6},{:.6},{:.6},{:#018x}",
                sample.build_us, sample.encode_us, sample.total_us, sample.checksum
            );
        }
    }
}

fn main() {
    let config = match Config::parse() {
        Ok(config) => config,
        Err(error) => {
            eprintln!("error: {error}");
            std::process::exit(2);
        }
    };
    let samples = measure(&config);
    report(&config, &samples);
}
