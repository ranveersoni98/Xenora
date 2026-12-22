// SPDX-License-Identifier: GPL-3.0-or-later

//! Synthetic session integration: XAudio2 mixing into the native output ring.
//!
//! The mixer and the ring are tested separately, so nothing today proves the
//! boundary between them: that a device quantum of interleaved stereo keeps
//! its channel order and sample values through the ring, that no quantum is
//! dropped while the device keeps pace, and that scripted guest operations
//! (buffer submission, volume, loop exit, rate change) land on the documented
//! processing-pass boundaries. This file drives both crates together as one
//! session and checks the delivered PCM and the per-voice event stream
//! exactly. Expected values are derived from the public XAudio2 contract
//! (`docs/runtime/xaudio2.md`), not from the mixer's own output.

use xenora_audio::{AudioDiagnostics, OfflineAudioSink};
use xenora_xaudio2::{
    BufferDesc, EngineId, Error, Event, Runtime, VoiceId, WaveFormat, clock::ProcessingEvent,
};

/// First byte of the synthetic guest audio memory.
const BASE: u64 = 0x1000_0000;
/// Device frames per processing pass: one 48 kHz quantum.
const QUANTUM: usize = 480;
/// Processing passes in one session.
const QUANTA: usize = 20;

/// A mono PCM16 WAVEFORMATEX at the given rate.
fn mono_pcm16(rate: u32) -> WaveFormat {
    let mut bytes = [0u8; 18];
    bytes[0..2].copy_from_slice(&1u16.to_le_bytes());
    bytes[2..4].copy_from_slice(&1u16.to_le_bytes());
    bytes[4..8].copy_from_slice(&rate.to_le_bytes());
    bytes[8..12].copy_from_slice(&(rate * 2).to_le_bytes());
    bytes[12..14].copy_from_slice(&2u16.to_le_bytes());
    bytes[14..16].copy_from_slice(&16u16.to_le_bytes());
    WaveFormat::parse(&bytes).unwrap()
}

/// A stereo PCM16 WAVEFORMATEX at the given rate.
fn stereo_pcm16(rate: u32) -> WaveFormat {
    let mut bytes = [0u8; 18];
    bytes[0..2].copy_from_slice(&1u16.to_le_bytes());
    bytes[2..4].copy_from_slice(&2u16.to_le_bytes());
    bytes[4..8].copy_from_slice(&rate.to_le_bytes());
    bytes[8..12].copy_from_slice(&(rate * 4).to_le_bytes());
    bytes[12..14].copy_from_slice(&4u16.to_le_bytes());
    bytes[14..16].copy_from_slice(&16u16.to_le_bytes());
    WaveFormat::parse(&bytes).unwrap()
}

/// Copy interleaved PCM16 samples into session memory and return their
/// guest address.
fn place(memory: &mut [u8], cursor: &mut usize, samples: &[i16]) -> u64 {
    let address = BASE + *cursor as u64;
    for sample in samples {
        memory[*cursor..*cursor + 2].copy_from_slice(&sample.to_le_bytes());
        *cursor += 2;
    }
    address
}

/// A deterministic non-symmetric ramp. Stereo frames differ between their
/// two channels, so a channel swap anywhere in the chain changes the output.
fn ramp(count: usize, stride: usize) -> Vec<i16> {
    (0..count)
        .map(|index| ((index * stride * 37) % 4000) as i16 - 2000)
        .collect()
}

/// One buffer description naming a whole memory region.
fn buffer(
    address: u64,
    bytes: u32,
    context: u64,
    looping: (u32, u32, u32),
    flags: u32,
) -> BufferDesc {
    BufferDesc {
        flags,
        audio_bytes: bytes,
        audio_data: address,
        play_begin: 0,
        play_length: 0,
        loop_begin: looping.0,
        loop_length: looping.1,
        loop_count: looping.2,
        context,
    }
}

/// Everything one scripted session produced, for assertions and for the
/// determinism check.
struct Session {
    blocks: Vec<f32>,
    delivered: Vec<f32>,
    events: Vec<(VoiceId, ProcessingEvent)>,
    diagnostics: AudioDiagnostics,
    volume_seen: Vec<f32>,
    ratio_seen: Vec<f32>,
}

#[allow(clippy::too_many_lines)]
fn run_session() -> Session {
    let mut memory = vec![0u8; 1 << 20];
    let mut cursor = 0usize;
    let mut runtime = Runtime::new();
    let engine: EngineId = runtime.create_engine(0, 1).unwrap();
    runtime
        .create_mastering_voice(engine, 2, 48_000, 0, 0, 0, 6)
        .unwrap();

    // Voice A: 48 kHz mono, two plain buffers submitted mid-session.
    let a = runtime
        .create_source_voice(engine, &mono_pcm16(48_000), 0, 2.0, 0, 0, 0)
        .unwrap();
    let a0 = place(&mut memory, &mut cursor, &ramp(2_000, 1));
    let a0_bytes = 2_000 * 2;
    let a1 = place(&mut memory, &mut cursor, &ramp(1_500, 2));
    let a1_bytes = 1_500 * 2;

    // Voice B: 44.1 kHz stereo, an endless loop ended by ExitLoop, then a
    // final end-of-stream buffer.
    let b = runtime
        .create_source_voice(engine, &stereo_pcm16(44_100), 0, 2.0, 0, 0, 0)
        .unwrap();
    let b0 = place(&mut memory, &mut cursor, &ramp(6_000, 1));
    let b0_bytes = 3_000 * 2 * 2;
    let b1 = place(&mut memory, &mut cursor, &ramp(2_400, 2));
    let b1_bytes = 1_200 * 2 * 2;
    runtime
        .submit_source_buffer(b, &buffer(b0, b0_bytes, 0xB0, (0, 0, 255), 0), 0)
        .unwrap();

    // Voice C: 22.05 kHz mono, still playing when the session ends.
    let c = runtime
        .create_source_voice(engine, &mono_pcm16(22_050), 0, 2.0, 0, 0, 0)
        .unwrap();
    let c0 = place(&mut memory, &mut cursor, &ramp(20_000, 1));
    let c0_bytes = 20_000 * 2;
    runtime
        .submit_source_buffer(c, &buffer(c0, c0_bytes, 0xC0, (0, 0, 0), 0), 0)
        .unwrap();

    let mut blocks = Vec::new();
    let mut delivered = Vec::new();
    let mut events = Vec::new();
    let mut volume_seen = Vec::new();
    let mut ratio_seen = Vec::new();
    let mut sink = OfflineAudioSink::new();

    for quantum in 0..QUANTA {
        // Scripted guest input issued between processing passes.
        match quantum {
            0 => {
                runtime.start(b, 0, 0).unwrap();
                runtime.start(c, 0, 0).unwrap();
            }
            1 => {
                runtime
                    .submit_source_buffer(a, &buffer(a0, a0_bytes, 0xA0, (0, 0, 0), 0), 0)
                    .unwrap();
                runtime.start(a, 0, 0).unwrap();
            }
            3 => runtime
                .submit_source_buffer(a, &buffer(a1, a1_bytes, 0xA1, (0, 0, 0), 0), 0)
                .unwrap(),
            6 => runtime
                .submit_source_buffer(
                    b,
                    &buffer(
                        b1,
                        b1_bytes,
                        0xB1,
                        (0, 0, 0),
                        xenora_xaudio2::consts::XAUDIO2_END_OF_STREAM,
                    ),
                    0,
                )
                .unwrap(),
            _ => {}
        }

        assert!(runtime.begin_processing_pass(engine).unwrap());
        // The engine-level pass events bracket the voice events of a pass.
        assert_eq!(
            runtime.engine_processing_pass_start(engine).unwrap(),
            xenora_xaudio2::clock::EngineProcessingEvent::PassStart
        );

        // Scripted guest input issued during the pass: ordinary calls defer
        // to the next pass boundary while the clock runs.
        match quantum {
            4 => runtime.set_volume(a, 0.5, 0).unwrap(),
            5 => runtime.exit_loop(b, 0).unwrap(),
            9 => runtime.set_frequency_ratio(c, 2.0, 0).unwrap(),
            _ => {}
        }
        if quantum == 4 {
            // Requested now, committed at the next pass boundary.
            assert_eq!(runtime.volume(a).unwrap(), 1.0);
            assert_eq!(runtime.requested_volume(a).unwrap(), 0.5);
        }
        if quantum == 9 {
            assert_eq!(runtime.frequency_ratio(c).unwrap(), 1.0);
            assert_eq!(runtime.requested_frequency_ratio(c).unwrap(), 2.0);
        }
        // The committed values this pass renders with.
        volume_seen.push(runtime.volume(a).unwrap());
        ratio_seen.push(runtime.frequency_ratio(c).unwrap());

        let (block, block_events) = runtime
            .render_engine(engine, QUANTUM, |address, output| {
                let start = usize::try_from(address - BASE)
                    .map_err(|_| Error::Pointer("audio address below session memory"))?;
                let data = memory
                    .get(start..start + output.len())
                    .ok_or(Error::Pointer("audio read leaves session memory"))?;
                output.copy_from_slice(data);
                Ok(())
            })
            .unwrap();
        assert_eq!(
            runtime.engine_processing_pass_end(engine).unwrap(),
            xenora_xaudio2::clock::EngineProcessingEvent::PassEnd
        );
        runtime.end_processing_pass(engine).unwrap();

        assert_eq!(block.len(), QUANTUM * 2);
        assert_eq!(
            block_events.last().map(|(_, event)| event),
            Some(&ProcessingEvent::PassEnd)
        );
        events.extend(block_events);
        blocks.extend_from_slice(&block);

        // The device pulls exactly one quantum per pass: the ring must never
        // overflow and never starve.
        assert_eq!(sink.push_interleaved(&block), Ok(QUANTUM));
        let mut device = [0.0f32; QUANTUM * 2];
        assert_eq!(sink.render_interleaved(&mut device), Ok(QUANTUM));
        delivered.extend_from_slice(&device);
    }

    // Per-voice event streams, derived from the documented buffer order.
    let events_of = |voice: VoiceId| -> Vec<Event> {
        events
            .iter()
            .filter(|(candidate, _)| *candidate == voice)
            .filter_map(|(_, event)| match event {
                ProcessingEvent::Playback(event) => Some(*event),
                _ => None,
            })
            .collect()
    };
    assert_eq!(
        events_of(a),
        [
            Event::BufferStart { context: 0xA0 },
            Event::BufferEnd { context: 0xA0 },
            Event::BufferStart { context: 0xA1 },
            Event::BufferEnd { context: 0xA1 },
        ],
        "voice A delivers both buffers once, in submission order"
    );
    assert_eq!(
        events_of(b),
        [
            Event::BufferStart { context: 0xB0 },
            Event::BufferEnd { context: 0xB0 },
            Event::BufferStart { context: 0xB1 },
            Event::BufferEnd { context: 0xB1 },
            Event::StreamEnd,
        ],
        "ExitLoop ends B's endless loop and the end-of-stream buffer follows"
    );
    assert_eq!(
        events_of(c),
        [Event::BufferStart { context: 0xC0 }],
        "C is still playing its first buffer when the session ends"
    );

    // The ring delivered exactly the mixed samples, in order and unclipped.
    assert_eq!(delivered, blocks);
    let diagnostics = sink.diagnostics();
    assert_eq!(diagnostics.rejected_frames, 0);
    assert_eq!(diagnostics.underrun_frames, 0);
    assert_eq!(diagnostics.underrun_events, 0);
    assert_eq!(diagnostics.submitted_frames, (QUANTA * QUANTUM) as u64);
    assert_eq!(diagnostics.rendered_frames, (QUANTA * QUANTUM) as u64);
    assert_eq!(sink.queued_frames(), 0);

    Session {
        blocks,
        delivered,
        events,
        diagnostics,
        volume_seen,
        ratio_seen,
    }
}

#[test]
fn scripted_session_mixes_into_the_output_ring_without_drops() {
    let session = run_session();
    // Deferred volume takes effect only after the pass that queued it: the
    // committed value is 1.0 through pass 4 and 0.5 from pass 5 on.
    assert_eq!(session.volume_seen[4], 1.0);
    assert_eq!(session.volume_seen[5], 0.5);
    // Same for the frequency ratio: requested in pass 9, committed in 10.
    assert_eq!(session.ratio_seen[9], 1.0);
    assert_eq!(session.ratio_seen[10], 2.0);
    assert!(session.blocks.iter().any(|sample| *sample != 0.0));
}

#[test]
fn the_same_script_delivers_bit_identical_audio_and_events() {
    let first = run_session();
    let second = run_session();
    assert_eq!(
        first.blocks.iter().map(|s| s.to_bits()).collect::<Vec<_>>(),
        second
            .blocks
            .iter()
            .map(|s| s.to_bits())
            .collect::<Vec<_>>()
    );
    assert_eq!(first.delivered, second.delivered);
    assert_eq!(first.events, second.events);
    assert_eq!(first.diagnostics, second.diagnostics);
}

#[test]
fn a_starved_device_counts_underruns_and_keeps_later_frames_in_order() {
    let mut sink = OfflineAudioSink::new();
    let mut device = [0.0f32; QUANTUM * 2];
    // Three empty pulls: each is one event, however many frames it misses.
    for _ in 0..3 {
        assert_eq!(sink.render_interleaved(&mut device), Ok(0));
    }
    assert_eq!(sink.diagnostics().underrun_frames, (3 * QUANTUM) as u64);
    assert_eq!(sink.diagnostics().underrun_events, 3);
    // Two frames pushed after the starve arrive first and unaltered; the
    // rest of the pull is silence, not stale or reordered data.
    assert_eq!(sink.push_interleaved(&[0.25, -0.5, 0.75, -1.0]), Ok(2));
    assert_eq!(sink.render_interleaved(&mut device), Ok(2));
    assert_eq!(&device[..4], [0.25, -0.5, 0.75, -1.0]);
    assert!(device[4..].iter().all(|sample| *sample == 0.0));
    assert_eq!(sink.diagnostics().underrun_events, 4);
}
