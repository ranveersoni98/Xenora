// SPDX-License-Identifier: GPL-3.0-or-later

//! Bit-identical mixer regression and opt-in throughput benchmark.
//!
//! `randomized_graph_output_is_bit_identical_to_the_recorded_baseline`
//! renders a deterministic pseudo-random voice graph twice (linear and cubic
//! interpolation) and compares two independent hashes of every unclipped f64
//! output sample and every playback event with constants recorded from the
//! mixer before its allocation and copy work was reduced. Any change to the
//! mixed arithmetic, routing order or event stream changes a hash.
//!
//! `mixer_throughput` is `--ignored` and reports blocks per second plus the
//! heap allocations per rendered block, counted by a wrapping global
//! allocator. Run it alone:
//!
//! ```text
//! cargo test --release -p xenora-xaudio2 --test mixer_regression \
//!     -- --ignored --nocapture
//! ```

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use xenora_xaudio2::{
    BufferDesc, EngineId, Error, Runtime, SampleFormat, VoiceId, WaveFormat,
    clock::ProcessingEvent, mixer::Interpolation,
};

// ---------------------------------------------------------------------------
// Allocation counting

struct CountingAllocator;

static ALLOCATIONS: AtomicUsize = AtomicUsize::new(0);
static ALLOCATED_BYTES: AtomicUsize = AtomicUsize::new(0);

thread_local! {
    /// Allocations made by this thread. Tests of one binary run in parallel,
    /// so a per-thread count is the only one a test can assert on without
    /// being disturbed by its neighbours. Const initialization does no
    /// allocation of its own, so recording here cannot recurse.
    static THREAD_ALLOCATIONS: Cell<usize> = const { Cell::new(0) };
}

fn record(layout_size: usize) {
    ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
    ALLOCATED_BYTES.fetch_add(layout_size, Ordering::Relaxed);
    THREAD_ALLOCATIONS.with(|count| count.set(count.get() + 1));
}

// SAFETY: every method forwards its arguments unchanged to the system
// allocator, which is a valid `GlobalAlloc`, and adds only relaxed counter
// updates that touch no allocation state.
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        record(layout.size());
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        record(layout.size());
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        record(new_size);
        unsafe { System.realloc(ptr, layout, new_size) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static GLOBAL: CountingAllocator = CountingAllocator;

// ---------------------------------------------------------------------------
// Deterministic workload

/// Guest address of the first byte of the synthetic audio memory.
const BASE: u64 = 0x1000_0000;
const MEMORY_BYTES: usize = 16 << 20;
/// Device frames per render block: one 48 kHz quantum.
const BLOCK_FRAMES: usize = 480;
const SOURCE_COUNT: usize = 32;

/// SplitMix64: fixed, self-contained, and independent of the standard
/// library's generator so the workload cannot drift with a toolchain update.
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Rng(seed)
    }

    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn unit(&mut self) -> f32 {
        (self.next_u64() >> 40) as f32 / (1u64 << 24) as f32
    }
}

struct Scene {
    runtime: Runtime,
    engine: EngineId,
    memory: Vec<u8>,
}

fn format_for(format: SampleFormat, channels: u16, rate: u32) -> WaveFormat {
    let align = match format {
        SampleFormat::Pcm8 => u32::from(channels),
        SampleFormat::Pcm16 => u32::from(channels) * 2,
        SampleFormat::Pcm24 => u32::from(channels) * 3,
        SampleFormat::Pcm32 | SampleFormat::Float32 => u32::from(channels) * 4,
        SampleFormat::MsAdpcm { .. } => unreachable!("the workload uses linear formats"),
    };
    WaveFormat {
        format,
        channels,
        sample_rate: rate,
        block_align: align as u16,
    }
}

fn encode(format: SampleFormat, rng: &mut Rng, samples: usize) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(samples * 2);
    for _ in 0..samples {
        match format {
            SampleFormat::Pcm8 => bytes.push(rng.next_u64() as u8),
            SampleFormat::Pcm16 => bytes.extend((rng.next_u64() as i16).to_le_bytes()),
            SampleFormat::Pcm24 => {
                let value = rng.next_u64() as i32;
                bytes.extend(value.to_le_bytes()[..3].iter());
            }
            SampleFormat::Pcm32 => bytes.extend((rng.next_u64() as i32).to_le_bytes()),
            SampleFormat::Float32 => {
                let value = (rng.unit() * 2.0 - 1.0) as f32;
                bytes.extend(value.to_le_bytes());
            }
            SampleFormat::MsAdpcm { .. } => unreachable!("the workload uses linear formats"),
        }
    }
    bytes
}

fn buffer_desc(
    address: u64,
    bytes: u32,
    context: u64,
    loop_count: u32,
    loop_end: u32,
) -> BufferDesc {
    BufferDesc {
        flags: 0,
        audio_bytes: bytes,
        audio_data: address,
        play_begin: 0,
        play_length: 0,
        loop_begin: 0,
        loop_length: loop_end,
        loop_count,
        context,
    }
}

/// Build one deterministic graph: 32 source voices in several formats and
/// rates, three chained submixes at different rates (48 kHz, 44.1 kHz and
/// 32 kHz mono), direct and multi-send routes, and randomized volumes,
/// matrices and frequency ratios.
fn build_scene(seed: u64, interpolation: Interpolation) -> Scene {
    let mut rng = Rng::new(seed);
    let mut runtime = Runtime::new();
    runtime.set_interpolation(interpolation);
    let engine = runtime.create_engine(0, 1).unwrap();
    let master = runtime
        .create_mastering_voice(engine, 2, 48_000, 0, 0, 0, 6)
        .unwrap();
    let sub_48 = runtime
        .create_submix_voice(engine, 2, 48_000, 0, 0)
        .unwrap();
    let sub_44 = runtime
        .create_submix_voice(engine, 2, 44_100, 0, 1)
        .unwrap();
    let sub_32 = runtime
        .create_submix_voice(engine, 1, 32_000, 0, 2)
        .unwrap();
    runtime.set_output_voices(sub_48, Some(&[sub_44])).unwrap();
    runtime.set_output_voices(sub_44, Some(&[sub_32])).unwrap();
    runtime.set_output_voices(sub_32, Some(&[master])).unwrap();
    // A non-identity matrix on the 2 -> 1 fold of the 32 kHz submix.
    runtime
        .set_output_matrix(sub_32, Some(master), 1, 2, &[0.625, 0.375], 0)
        .unwrap();

    let mut memory = vec![0u8; MEMORY_BYTES];
    let mut cursor = 0usize;
    let formats = [
        SampleFormat::Pcm16,
        SampleFormat::Pcm16,
        SampleFormat::Pcm8,
        SampleFormat::Float32,
        SampleFormat::Pcm24,
        SampleFormat::Pcm32,
    ];
    let rates = [48_000u32, 44_100, 32_000];
    let ratios = [1.0f32, 0.5, 1.5, 2.0];
    for index in 0..SOURCE_COUNT {
        let format = formats[index % formats.len()];
        let channels: u16 = match index % 7 {
            0 => 6,
            1 | 2 => 2,
            _ => 1,
        };
        let rate = rates[index % rates.len()];
        let wave = format_for(format, channels, rate);
        let frames = 4096usize;
        let samples = frames * usize::from(channels);
        let bytes = encode(format, &mut rng, samples);
        memory[cursor..cursor + bytes.len()].copy_from_slice(&bytes);
        let address = BASE + cursor as u64;
        cursor += bytes.len();
        // A second buffer so finite-loop voices report buffer ends too.
        let second = encode(format, &mut rng, samples);
        memory[cursor..cursor + second.len()].copy_from_slice(&second);
        let second_address = BASE + cursor as u64;
        cursor += second.len();

        let voice = runtime
            .create_source_voice(engine, &wave, 0, 4.0, 0, 0, 0)
            .unwrap();
        // Every third voice loops its first buffer forever; the others loop
        // once and then play the second buffer to its end.
        let (loops, loop_end) = if index % 3 == 0 {
            (255, frames as u32)
        } else {
            (1, frames as u32 / 2)
        };
        runtime
            .submit_source_buffer(
                voice,
                &buffer_desc(address, bytes.len() as u32, address, loops, loop_end),
                0,
            )
            .unwrap();
        runtime
            .submit_source_buffer(
                voice,
                &buffer_desc(second_address, second.len() as u32, second_address, 0, 0),
                0,
            )
            .unwrap();
        runtime
            .set_frequency_ratio(voice, ratios[index % ratios.len()], 0)
            .unwrap();
        runtime.set_volume(voice, 0.25 + rng.unit(), 0).unwrap();
        let gains: Vec<f32> = (0..channels).map(|_| 0.5 + rng.unit()).collect();
        runtime.set_channel_volumes(voice, &gains, 0).unwrap();
        match index % 5 {
            0 => runtime.set_output_voices(voice, Some(&[master])).unwrap(),
            1 => runtime.set_output_voices(voice, Some(&[sub_44])).unwrap(),
            2 => runtime
                .set_output_voices(voice, Some(&[sub_48, master]))
                .unwrap(),
            _ => runtime.set_output_voices(voice, Some(&[sub_48])).unwrap(),
        }
        runtime.start(voice, 0, 0).unwrap();
    }
    Scene {
        runtime,
        engine,
        memory,
    }
}

fn render_block(
    runtime: &mut Runtime,
    engine: EngineId,
    memory: &[u8],
) -> (Vec<f64>, Vec<(VoiceId, ProcessingEvent)>) {
    runtime
        .render_engine_unclipped(engine, BLOCK_FRAMES, |address, output| {
            let start = usize::try_from(
                address
                    .checked_sub(BASE)
                    .ok_or(Error::Pointer("audio address below the synthetic memory"))?,
            )
            .map_err(|_| Error::Pointer("audio address"))?;
            let data = memory
                .get(start..start + output.len())
                .ok_or(Error::Pointer("audio read leaves the synthetic memory"))?;
            output.copy_from_slice(data);
            Ok(())
        })
        .unwrap()
}

fn fnv(hash: &mut u64, value: u64) {
    *hash ^= value;
    *hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
}

fn mix(hash: &mut u64, value: u64) {
    *hash = (*hash ^ value)
        .wrapping_mul(0x9E37_79B9_7F4A_7C15)
        .rotate_left(29);
}

/// Render a fixed number of blocks and return (FNV, mixed, sample count).
fn render_hashes(interpolation: Interpolation, blocks: usize) -> (u64, u64, usize) {
    let mut scene = build_scene(0x5EED_2026, interpolation);
    let mut first = 0xcbf2_9ce4_8422_2325u64;
    let mut second = 0x9E37_79B9_7F4A_7C15u64;
    let mut samples = 0usize;
    for _ in 0..blocks {
        let memory = &scene.memory;
        let (pcm, events) = render_block(&mut scene.runtime, scene.engine, memory);
        for sample in &pcm {
            samples += 1;
            fnv(&mut first, sample.to_bits());
            mix(&mut second, sample.to_bits());
        }
        for (voice, event) in &events {
            for byte in format!("{voice:?}|{event:?}").bytes() {
                fnv(&mut first, u64::from(byte));
                mix(&mut second, u64::from(byte));
            }
        }
    }
    (first, second, samples)
}

#[test]
fn randomized_graph_output_is_bit_identical_to_the_recorded_baseline() {
    // Captured from the mixer before its per-block allocations were reduced.
    // Two independent hashes over every f64 output bit and every playback
    // event, so a change in either the mixed values or the event stream fails.
    assert_eq!(
        render_hashes(Interpolation::Linear, 64),
        (9_166_583_426_001_660_071, 5_599_024_932_513_316_290, 61_440),
        "linear interpolation baseline changed"
    );
    assert_eq!(
        render_hashes(Interpolation::Cubic, 64),
        (
            5_902_485_513_128_867_915,
            14_673_204_283_089_791_390,
            61_440
        ),
        "cubic interpolation baseline changed"
    );
}

#[test]
fn a_steady_state_block_reuses_every_internal_buffer() {
    let mut scene = build_scene(0x5EED_2026, Interpolation::Linear);
    // Warm-up: buses, source scratch, decoded-span caches and the event
    // high-water capacity grow here.
    for _ in 0..8 {
        let memory = &scene.memory;
        render_block(&mut scene.runtime, scene.engine, memory);
    }
    const MEASURED_BLOCKS: usize = 16;
    let before = THREAD_ALLOCATIONS.with(Cell::get);
    for _ in 0..MEASURED_BLOCKS {
        let memory = &scene.memory;
        render_block(&mut scene.runtime, scene.engine, memory);
    }
    let allocations = THREAD_ALLOCATIONS.with(Cell::get) - before;
    // Only the two buffers handed to the caller are fresh per block: the
    // interleaved device PCM and the playback event list. Every internal
    // buffer is reused, so the count does not grow with the 32 sources or
    // with the number of events they reach. Regrowing the event list per
    // source (the pre-fix shape) measured more than seven per block here.
    assert_eq!(
        allocations,
        MEASURED_BLOCKS * 2,
        "a steady-state block must allocate only its two returned buffers"
    );
}

#[test]
#[ignore = "throughput/allocation benchmark; run with --release --ignored --nocapture"]
fn mixer_throughput() {
    // `XENORA_MIXER_BENCH_BLOCKS` lengthens the run for profiling.
    let blocks: usize = std::env::var("XENORA_MIXER_BENCH_BLOCKS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(400);
    for interpolation in [Interpolation::Linear, Interpolation::Cubic] {
        let mut scene = build_scene(0x5EED_2026, interpolation);
        for _ in 0..16 {
            let memory = &scene.memory;
            render_block(&mut scene.runtime, scene.engine, memory);
        }
        let allocations = ALLOCATIONS.load(Ordering::Relaxed);
        let bytes = ALLOCATED_BYTES.load(Ordering::Relaxed);
        let started = Instant::now();
        for _ in 0..blocks {
            let memory = &scene.memory;
            render_block(&mut scene.runtime, scene.engine, memory);
        }
        let elapsed = started.elapsed();
        let allocations = ALLOCATIONS.load(Ordering::Relaxed) - allocations;
        let bytes = ALLOCATED_BYTES.load(Ordering::Relaxed) - bytes;
        let seconds = elapsed.as_secs_f64();
        println!(
            "[mixer-bench] interpolation={interpolation:?} blocks={blocks} \
             frames={} elapsed_ms={:.2} blocks_per_s={:.1} frames_per_s={:.0} \
             allocs_per_block={:.2} bytes_per_block={:.1}",
            blocks * BLOCK_FRAMES,
            seconds * 1e3,
            blocks as f64 / seconds,
            blocks as f64 * BLOCK_FRAMES as f64 / seconds,
            allocations as f64 / blocks as f64,
            bytes as f64 / blocks as f64,
        );
    }
}
