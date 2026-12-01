// SPDX-License-Identifier: GPL-3.0-or-later

use xenora_xaudio2::{
    BufferDesc, EngineId, Error, Event, Runtime, VoiceId, WaveFormat, clock::ProcessingEvent,
};

const BASE: u64 = 0x1000;

fn pcm16(channels: u16) -> WaveFormat {
    let alignment = channels * 2;
    let mut bytes = Vec::new();
    for field in [1u16, channels] {
        bytes.extend(field.to_le_bytes());
    }
    bytes.extend(48_000u32.to_le_bytes());
    bytes.extend((48_000u32 * u32::from(alignment)).to_le_bytes());
    bytes.extend(alignment.to_le_bytes());
    bytes.extend(16u16.to_le_bytes());
    WaveFormat::parse(&bytes).unwrap()
}

fn setup(channels: u32) -> (Runtime, EngineId, VoiceId) {
    let mut rt = Runtime::new();
    let engine = rt.create_engine(0, 1).unwrap();
    let master = rt
        .create_mastering_voice(engine, channels, 48_000, 0, 0, 0, 6)
        .unwrap();
    (rt, engine, master)
}

fn source(
    rt: &mut Runtime,
    engine: EngineId,
    channels: u16,
    address: u64,
    samples: &[i16],
) -> VoiceId {
    let voice = rt
        .create_source_voice(engine, &pcm16(channels), 0, 2.0, 0, 0, 0)
        .unwrap();
    rt.submit_source_buffer(
        voice,
        &BufferDesc {
            flags: 0,
            audio_bytes: (samples.len() * 2) as u32,
            audio_data: address,
            play_begin: 0,
            play_length: 0,
            loop_begin: 0,
            loop_length: 0,
            loop_count: 0,
            context: address,
        },
        0,
    )
    .unwrap();
    voice
}

fn bytes(samples: &[i16]) -> Vec<u8> {
    samples
        .iter()
        .flat_map(|sample| sample.to_le_bytes())
        .collect()
}

fn read_pcm(pcm: &[u8], address: u64, output: &mut [u8]) -> Result<(), Error> {
    let start = usize::try_from(
        address
            .checked_sub(BASE)
            .ok_or(Error::Pointer("below buffer"))?,
    )
    .map_err(|_| Error::Pointer("address"))?;
    let data = pcm
        .get(start..start + output.len())
        .ok_or(Error::Pointer("outside buffer"))?;
    output.copy_from_slice(data);
    Ok(())
}

fn mono_to_stereo(samples: &[f32]) -> Vec<f32> {
    samples.iter().flat_map(|s| [*s, *s]).collect()
}

#[test]
fn sine_linear_resampling_and_phase_are_exact_across_chunks() {
    let (mut rt, engine, _) = setup(2);
    let pcm = bytes(&[0, 16384, 0, -16384]);
    let voice = rt
        .create_source_voice(engine, &pcm16(1), 0, 2.0, 0, 0, 0)
        .unwrap();
    rt.set_source_sample_rate(voice, 24000).unwrap();
    rt.submit_source_buffer(
        voice,
        &BufferDesc {
            flags: 0,
            audio_bytes: 8,
            audio_data: BASE,
            play_begin: 0,
            play_length: 0,
            loop_begin: 0,
            loop_length: 0,
            loop_count: 0,
            context: 7,
        },
        0,
    )
    .unwrap();
    rt.start(voice, 0, 0).unwrap();
    let (first, _) = rt
        .render_engine(engine, 3, |a, o| read_pcm(&pcm, a, o))
        .unwrap();
    let (rest, events) = rt
        .render_engine(engine, 5, |a, o| read_pcm(&pcm, a, o))
        .unwrap();
    assert_eq!(
        [first, rest].concat(),
        mono_to_stereo(&[0.0, 0.25, 0.5, 0.25, 0.0, -0.25, -0.5, -0.5])
    );
    assert!(events.contains(&(
        voice,
        ProcessingEvent::Playback(Event::BufferEnd { context: 7 })
    )));
    assert_eq!(rt.state(voice, 0).unwrap().samples_played, 4);
}

#[test]
fn loop_seam_interpolates_to_loop_begin_and_preserves_context() {
    let (mut rt, engine, _) = setup(2);
    let pcm = bytes(&[0, 16384, -16384, 8192]);
    let voice = rt
        .create_source_voice(engine, &pcm16(1), 0, 2.0, 0, 0, 0)
        .unwrap();
    rt.set_source_sample_rate(voice, 24000).unwrap();
    rt.submit_source_buffer(
        voice,
        &BufferDesc {
            flags: 0,
            audio_bytes: 8,
            audio_data: BASE,
            play_begin: 0,
            play_length: 0,
            loop_begin: 1,
            loop_length: 2,
            loop_count: 1,
            context: 9,
        },
        0,
    )
    .unwrap();
    rt.start(voice, 0, 0).unwrap();
    let (out, events) = rt
        .render_engine(engine, 12, |a, o| read_pcm(&pcm, a, o))
        .unwrap();
    assert_eq!(
        out,
        mono_to_stereo(&[
            0.0, 0.25, 0.5, 0.0, -0.5, 0.0, 0.5, 0.0, -0.5, -0.125, 0.25, 0.25
        ])
    );
    assert_eq!(
        events,
        vec![
            (
                voice,
                ProcessingEvent::Playback(Event::BufferStart { context: 9 })
            ),
            (
                voice,
                ProcessingEvent::Playback(Event::LoopEnd { context: 9 })
            ),
            (
                voice,
                ProcessingEvent::Playback(Event::BufferEnd { context: 9 })
            ),
            (voice, ProcessingEvent::PassEnd)
        ]
    );
}

#[test]
fn deferred_gain_and_graph_routing_are_sample_atomic() {
    let (mut rt, engine, master) = setup(2);
    let sub = rt.create_submix_voice(engine, 2, 48000, 0, 1).unwrap();
    let other = rt.create_submix_voice(engine, 2, 48000, 0, 0).unwrap();
    let pcm = bytes(&[16384, 16384, 16384, 16384]);
    let voice = source(&mut rt, engine, 1, BASE, &[16384; 4]);
    rt.set_output_voices(voice, Some(&[other])).unwrap();
    rt.set_output_voices(other, Some(&[sub])).unwrap();
    assert!(rt.set_output_voices(sub, Some(&[other])).is_err());
    assert!(rt.destroy_voice(sub).is_err());
    rt.start(voice, 0, 15).unwrap();
    rt.set_volume(voice, 0.5, 15).unwrap();
    rt.set_output_matrix(sub, Some(master), 2, 2, &[1.0, 0.0, 0.0, 0.0], 15)
        .unwrap();
    rt.set_channel_volumes(other, &[0.5, 1.0], 15).unwrap();
    rt.set_volume(voice, 1.0, 16).unwrap();
    assert_eq!(rt.volume(voice).unwrap(), 1.0);
    assert_eq!(
        rt.render_engine(engine, 1, |a, o| read_pcm(&pcm, a, o))
            .unwrap()
            .0,
        [0.0, 0.0]
    );
    rt.commit_changes(engine, 15).unwrap();
    assert_eq!(
        rt.render_engine(engine, 2, |a, o| read_pcm(&pcm, a, o))
            .unwrap()
            .0,
        [0.125, 0.0, 0.125, 0.0]
    );
    rt.commit_changes(engine, 16).unwrap();
    assert_eq!(
        rt.render_engine(engine, 2, |a, o| read_pcm(&pcm, a, o))
            .unwrap()
            .0,
        [0.25, 0.0, 0.25, 0.0]
    );
    rt.destroy_voice(voice).unwrap();
    rt.destroy_voice(other).unwrap();
    rt.destroy_voice(sub).unwrap();
    rt.destroy_voice(master).unwrap();
    assert_eq!(rt.diagnostics().submix_voices, 0);
}

#[test]
fn simultaneous_voices_clip_only_the_final_output_and_fade_at_commit() {
    let (mut rt, engine, _) = setup(2);
    let a = source(&mut rt, engine, 1, BASE, &[24576; 4]);
    let b = source(&mut rt, engine, 1, BASE + 8, &[24576; 4]);
    let pcm = bytes(&[24576; 8]);
    rt.start(a, 0, 0).unwrap();
    rt.start(b, 0, 0).unwrap();
    assert_eq!(
        rt.render_engine(engine, 1, |a, o| read_pcm(&pcm, a, o))
            .unwrap()
            .0,
        [1.0, 1.0]
    );
    rt.set_volume(a, 0.5, 1).unwrap();
    rt.set_volume(b, 0.5, 1).unwrap();
    rt.commit_changes(engine, 1).unwrap();
    assert_eq!(
        rt.render_engine(engine, 1, |a, o| read_pcm(&pcm, a, o))
            .unwrap()
            .0,
        [0.75, 0.75]
    );
    rt.set_volume(a, 0.0, 0).unwrap();
    rt.set_volume(b, 0.0, 0).unwrap();
    assert_eq!(
        rt.render_engine(engine, 2, |a, o| read_pcm(&pcm, a, o))
            .unwrap()
            .0,
        [0.0; 4]
    );
}

#[test]
fn invalid_memory_does_not_advance_any_voice_in_the_render() {
    let (mut rt, engine, _) = setup(2);
    let a = source(&mut rt, engine, 1, BASE, &[100; 4]);
    let b = source(&mut rt, engine, 1, BASE + 8, &[200; 4]);
    rt.start(a, 0, 0).unwrap();
    rt.start(b, 0, 0).unwrap();
    let pcm = bytes(&[100; 4]);
    assert!(matches!(
        rt.render_engine(engine, 4, |a, o| read_pcm(&pcm, a, o)),
        Err(Error::Pointer(_))
    ));
    assert_eq!(rt.state(a, 0).unwrap().samples_played, 0);
    assert_eq!(rt.state(b, 0).unwrap().samples_played, 0);
}

#[test]
fn stopping_engine_commits_all_sets_and_stopped_commands_are_immediate() {
    let (mut rt, engine, _) = setup(2);
    let a = source(&mut rt, engine, 1, BASE, &[100; 4]);
    rt.set_volume(a, 0.25, 10).unwrap();
    rt.set_frequency_ratio(a, 1.5, 20).unwrap();
    rt.stop_engine(engine).unwrap();
    assert_eq!(rt.volume(a).unwrap(), 0.25);
    assert_eq!(rt.frequency_ratio(a).unwrap(), 1.5);
    rt.set_volume(a, 0.75, 30).unwrap();
    assert_eq!(rt.volume(a).unwrap(), 0.75);
    assert!(rt.set_volume(a, 1.0, u32::MAX).is_err());
}

#[test]
fn asymmetric_output_matrix_uses_destination_major_indexing() {
    let (mut rt, engine, master) = setup(2);
    let samples = [16384, 8192];
    let voice = source(&mut rt, engine, 2, BASE, &samples);
    rt.set_channel_volumes(voice, &[0.5, -1.0], 0).unwrap();
    rt.set_output_matrix(voice, Some(master), 2, 2, &[1.0, 0.25, -0.5, 0.75], 0)
        .unwrap();
    rt.set_volume(voice, 0.5, 0).unwrap();
    rt.set_volume(master, 0.5, 0).unwrap();
    rt.start(voice, 0, 0).unwrap();
    let pcm = bytes(&samples);
    // Input (1/2,1/4), channel gains (1/2,-1), matrix rows (1,1/4)
    // and (-1/2,3/4), and two overall gains of 1/2.
    let (output, _) = rt
        .render_engine(engine, 1, |a, o| read_pcm(&pcm, a, o))
        .unwrap();
    assert_eq!(output, [0.046875, -0.078125]);
}

#[test]
fn six_channel_default_identity_and_device_fold_down() {
    let (mut rt, engine, _) = setup(6);
    let samples = [4096, 8192, 4096, 24576, 8192, -8192];
    let voice = source(&mut rt, engine, 6, BASE, &samples);
    let expected_matrix: Vec<f32> = (0..36)
        .map(|index| if index % 7 == 0 { 1.0 } else { 0.0 })
        .collect();
    assert_eq!(rt.output_sends(voice).unwrap()[0].1, expected_matrix);
    rt.start(voice, 0, 0).unwrap();
    let pcm = bytes(&samples);
    let (output, _) = rt
        .render_engine(engine, 1, |a, o| read_pcm(&pcm, a, o))
        .unwrap();
    // Bounded device fold-down: L/R direct, center and own-side
    // surround at sqrt(1/2), LFE excluded.
    let weight = (0.5f64).sqrt();
    assert_eq!(
        output,
        [
            (0.125 + weight * 0.375) as f32,
            (0.25 - weight * 0.125) as f32
        ]
    );
}

#[test]
fn cross_rate_bus_conversion_preserves_history_on_render_chunk_splits() {
    let samples = [0, 16384, 0, -16384, 0, 16384, 0, -16384];
    let pcm = bytes(&samples);
    for use_submix in [false, true] {
        let make = || {
            let mut rt = Runtime::new();
            let engine = rt.create_engine(0, 1).unwrap();
            rt.create_mastering_voice(
                engine,
                2,
                if use_submix { 48000 } else { 44100 },
                0,
                0,
                0,
                6,
            )
            .unwrap();
            let voice = rt
                .create_source_voice(engine, &pcm16(1), 0, 2.0, 0, 0, 0)
                .unwrap();
            rt.set_source_sample_rate(voice, 44100).unwrap();
            if use_submix {
                let submix = rt.create_submix_voice(engine, 2, 44100, 0, 1).unwrap();
                rt.set_output_voices(voice, Some(&[submix])).unwrap();
            }
            rt.submit_source_buffer(
                voice,
                &BufferDesc {
                    flags: 0,
                    audio_bytes: 16,
                    audio_data: BASE,
                    play_begin: 0,
                    play_length: 0,
                    loop_begin: 0,
                    loop_length: 0,
                    loop_count: 0,
                    context: 1,
                },
                0,
            )
            .unwrap();
            rt.start(voice, 0, 0).unwrap();
            (rt, engine, voice)
        };
        let (mut whole, engine, voice) = make();
        let (output, _) = whole
            .render_engine(engine, 6, |a, o| read_pcm(&pcm, a, o))
            .unwrap();
        // 44.1/48 = 147/160. The unequal-rate causal converter uses one
        // input sample of delay: output indices 0 and 1 hold sample zero;
        // index 2 blends samples 0 and 1 with fraction 134/160;
        // index 3 blends 1 and 2, and so on.
        assert_eq!(
            output,
            mono_to_stereo(&[0.0, 0.0, 0.41875, 0.121875, -0.3375, -0.203125])
        );
        assert_eq!(whole.state(voice, 0).unwrap().samples_played, 6);
        let (mut split, engine, voice) = make();
        let mut split_output = Vec::new();
        for count in [1, 2, 1, 2] {
            split_output.extend(
                split
                    .render_engine(engine, count, |a, o| read_pcm(&pcm, a, o))
                    .unwrap()
                    .0,
            );
        }
        assert_eq!(split_output, output);
        assert_eq!(split.state(voice, 0).unwrap().samples_played, 6);
    }
}

#[test]
fn requested_values_and_out_of_order_commits_are_distinct() {
    let (mut rt, engine, _) = setup(2);
    let voice = source(&mut rt, engine, 1, BASE, &[8192]);
    rt.set_volume(voice, 0.5, 7).unwrap();
    rt.set_volume(voice, 0.75, 8).unwrap();
    assert_eq!(rt.requested_volume(voice).unwrap(), 0.75);
    assert_eq!(rt.volume(voice).unwrap(), 1.0);
    rt.commit_changes(engine, 8).unwrap();
    assert_eq!(rt.volume(voice).unwrap(), 0.75);
    rt.commit_changes(engine, 7).unwrap();
    assert_eq!(rt.volume(voice).unwrap(), 0.5);
    assert_eq!(rt.requested_volume(voice).unwrap(), 0.75);
}

#[test]
fn callback_segments_dispatch_start_before_reads_and_preserve_high_ratio_residual() {
    let (mut rt, engine, _) = setup(2);
    let voice = source(&mut rt, engine, 1, BASE, &[8192]);
    rt.submit_source_buffer(
        voice,
        &BufferDesc {
            flags: 0,
            audio_bytes: 6,
            audio_data: BASE + 2,
            play_begin: 0,
            play_length: 0,
            loop_begin: 0,
            loop_length: 0,
            loop_count: 0,
            context: 20,
        },
        0,
    )
    .unwrap();
    rt.set_source_callbacks(voice, true).unwrap();
    rt.set_frequency_ratio(voice, 2.0, 0).unwrap();
    rt.start(voice, 0, 0).unwrap();
    assert_eq!(
        rt.prepare_render_events(engine).unwrap(),
        [(
            voice,
            ProcessingEvent::Playback(Event::BufferStart { context: BASE })
        )]
    );
    assert!(rt.prepare_render_events(engine).unwrap().is_empty());
    assert_eq!(rt.render_segment_limit(engine, 8).unwrap(), 1);
    let pcm = bytes(&[8192, 8192, 16384, 24576]);
    let (first, events) = rt
        .render_engine_segment_unclipped(engine, 1, |a, o| {
            assert_eq!(a, BASE); // no pre-read of the next buffer
            assert_eq!(o.len(), 2);
            read_pcm(&pcm, a, o)
        })
        .unwrap();
    assert_eq!(first, [0.25, 0.25]);
    assert_eq!(
        events,
        [(
            voice,
            ProcessingEvent::Playback(Event::BufferEnd { context: BASE })
        )]
    );
    assert_eq!(
        rt.prepare_render_events(engine).unwrap(),
        [(
            voice,
            ProcessingEvent::Playback(Event::BufferStart { context: 20 })
        )]
    );
    assert!(rt.prepare_render_events(engine).unwrap().is_empty()); // residual skip of one input frame
    assert_eq!(rt.render_segment_limit(engine, 8).unwrap(), 1);
    let (second, events) = rt
        .render_engine_segment_unclipped(engine, 1, |a, o| read_pcm(&pcm, a, o))
        .unwrap();
    assert_eq!(second, [0.5, 0.5]);
    assert_eq!(
        events,
        [(
            voice,
            ProcessingEvent::Playback(Event::BufferEnd { context: 20 })
        )]
    );
    assert!(rt.finish_render_events(engine).unwrap().is_empty());
    assert_eq!(rt.state(voice, 0).unwrap().samples_played, 4);
}

#[test]
fn source_read_error_identifies_buffer_without_consuming_it() {
    let (mut rt, engine, _) = setup(2);
    let voice = source(&mut rt, engine, 1, BASE, &[8192]);
    rt.start(voice, 0, 0).unwrap();
    let failure = rt
        .render_engine_segment_unclipped(engine, 1, |_, _| Err(Error::Pointer("test read fault")))
        .unwrap_err();
    assert_eq!(failure.voice, Some(voice));
    assert_eq!(failure.context, BASE);
    assert!(matches!(failure.error, Error::Pointer(_)));
    assert_eq!(rt.state(voice, 0).unwrap().samples_played, 0);
}

#[test]
fn initial_ratio_respects_creation_maximum() {
    let (mut rt, engine, _) = setup(2);
    let voice = rt
        .create_source_voice(engine, &pcm16(1), 0, 0.5, 0, 0, 0)
        .unwrap();
    assert_eq!(rt.frequency_ratio(voice).unwrap(), 0.5);
    assert_eq!(rt.requested_frequency_ratio(voice).unwrap(), 0.5);
}

#[test]
fn bounded_cubic_interpolation_uses_four_logical_neighbors_across_chunks() {
    use xenora_xaudio2::mixer::Interpolation;

    let pcm = bytes(&[0, 16384, 0, -16384]);
    let make = || {
        let (mut rt, engine, _) = setup(2);
        assert_eq!(rt.interpolation(), Interpolation::Linear);
        rt.set_interpolation(Interpolation::Cubic);
        let voice = rt
            .create_source_voice(engine, &pcm16(1), 0, 2.0, 0, 0, 0)
            .unwrap();
        rt.set_source_sample_rate(voice, 24000).unwrap();
        rt.submit_source_buffer(
            voice,
            &BufferDesc {
                flags: 0,
                audio_bytes: 8,
                audio_data: BASE,
                play_begin: 0,
                play_length: 0,
                loop_begin: 0,
                loop_length: 0,
                loop_count: 0,
                context: 1,
            },
            0,
        )
        .unwrap();
        rt.start(voice, 0, 0).unwrap();
        (rt, engine, voice)
    };
    let (mut whole, engine, _) = make();
    let (output, _) = whole
        .render_engine(engine, 8, |a, o| read_pcm(&pcm, a, o))
        .unwrap();
    // At the midpoint, Catmull–Rom weights are (-1, 9, 9, -1)/16.
    // Unavailable edge samples repeat the nearest endpoint.
    assert_eq!(
        output,
        mono_to_stereo(&[0.0, 0.28125, 0.5, 0.3125, 0.0, -0.28125, -0.5, -0.5])
    );
    let (mut split, engine, voice) = make();
    let mut actual = Vec::new();
    for count in [1, 3, 1, 2, 1] {
        actual.extend(
            split
                .render_engine(engine, count, |a, o| read_pcm(&pcm, a, o))
                .unwrap()
                .0,
        );
    }
    assert_eq!(actual, output);
    assert_eq!(split.state(voice, 0).unwrap().samples_played, 4);
}

#[test]
fn cubic_loop_neighbors_follow_logical_playback_order() {
    use xenora_xaudio2::mixer::Interpolation;

    let (mut rt, engine, _) = setup(2);
    rt.set_interpolation(Interpolation::Cubic);
    let pcm = bytes(&[0, 16384, -16384, 8192]);
    let voice = rt
        .create_source_voice(engine, &pcm16(1), 0, 2.0, 0, 0, 0)
        .unwrap();
    rt.set_source_sample_rate(voice, 24000).unwrap();
    rt.submit_source_buffer(
        voice,
        &BufferDesc {
            flags: 0,
            audio_bytes: 8,
            audio_data: BASE,
            play_begin: 0,
            play_length: 0,
            loop_begin: 1,
            loop_length: 2,
            loop_count: 1,
            context: 1,
        },
        0,
    )
    .unwrap();
    rt.start(voice, 0, 0).unwrap();
    let (output, _) = rt
        .render_engine(engine, 12, |a, o| read_pcm(&pcm, a, o))
        .unwrap();
    // Logical input playback order is [0,.5,-.5,.5,-.5,.25].
    assert_eq!(
        output,
        mono_to_stereo(&[
            0.0, 0.3125, 0.5, -0.03125, -0.5, 0.0, 0.5, 0.015625, -0.5, -0.1875, 0.25, 0.25
        ])
    );
}

#[test]
fn cubic_does_not_read_next_callback_buffer_and_retains_predecessor() {
    use xenora_xaudio2::mixer::Interpolation;

    let (mut rt, engine, _) = setup(2);
    rt.set_interpolation(Interpolation::Cubic);
    let voice = rt
        .create_source_voice(engine, &pcm16(1), 0, 2.0, 0, 0, 0)
        .unwrap();
    rt.set_source_sample_rate(voice, 24000).unwrap();
    for (address, context) in [(BASE, 1), (BASE + 4, 2)] {
        rt.submit_source_buffer(
            voice,
            &BufferDesc {
                flags: 0,
                audio_bytes: 4,
                audio_data: address,
                play_begin: 0,
                play_length: 0,
                loop_begin: 0,
                loop_length: 0,
                loop_count: 0,
                context,
            },
            0,
        )
        .unwrap();
    }
    rt.set_source_callbacks(voice, true).unwrap();
    rt.start(voice, 0, 0).unwrap();
    let pcm = bytes(&[0, 16384, -16384, 0]);
    assert_eq!(
        rt.prepare_render_events(engine).unwrap(),
        [(
            voice,
            ProcessingEvent::Playback(Event::BufferStart { context: 1 })
        )]
    );
    assert_eq!(rt.render_segment_limit(engine, 8).unwrap(), 4);
    let (first, events) = rt
        .render_engine_segment_unclipped(engine, 4, |address, output| {
            assert_eq!(address, BASE);
            assert_eq!(output.len(), 4);
            read_pcm(&pcm, address, output)
        })
        .unwrap();
    assert_eq!(first, [0.0, 0.0, 0.25, 0.25, 0.5, 0.5, 0.5, 0.5]);
    assert_eq!(
        events,
        [(
            voice,
            ProcessingEvent::Playback(Event::BufferEnd { context: 1 })
        )]
    );
    assert_eq!(
        rt.prepare_render_events(engine).unwrap(),
        [(
            voice,
            ProcessingEvent::Playback(Event::BufferStart { context: 2 })
        )]
    );
    let (next, events) = rt
        .render_engine_segment_unclipped(engine, 4, |address, output| {
            assert_eq!(address, BASE + 4); // previous buffer may now be freed
            assert_eq!(output.len(), 4);
            read_pcm(&pcm, address, output)
        })
        .unwrap();
    assert_eq!(next, [-0.5, -0.5, -0.3125, -0.3125, 0.0, 0.0, 0.0, 0.0]);
    assert_eq!(
        events,
        [(
            voice,
            ProcessingEvent::Playback(Event::BufferEnd { context: 2 })
        )]
    );
}

#[test]
fn started_empty_source_only_keeps_processing_for_a_callback() {
    let (mut rt, engine, _) = setup(2);
    let voice = source(&mut rt, engine, 1, BASE, &[8192]);
    rt.start(voice, 0, 0).unwrap();
    assert!(rt.has_started_voices());
    let pcm = bytes(&[8192]);
    rt.render_engine(engine, 1, |a, o| read_pcm(&pcm, a, o))
        .unwrap();
    assert!(!rt.has_started_voices());
    rt.set_source_callbacks(voice, true).unwrap();
    assert!(rt.has_started_voices());
}

#[test]
fn ordinary_operation_sets_commit_only_at_next_pass_boundary() {
    let (mut rt, engine, _) = setup(2);
    let samples = [16384; 12];
    let pcm = bytes(&samples);
    let voice = source(&mut rt, engine, 1, BASE, &samples);
    rt.start(voice, 0, 0).unwrap();
    assert!(rt.begin_processing_pass(engine).unwrap());
    assert_eq!(
        rt.render_engine(engine, 1, |a, o| read_pcm(&pcm, a, o))
            .unwrap()
            .0,
        [0.5, 0.5]
    );
    rt.set_volume(voice, 0.5, 0).unwrap(); // ordinary COMMIT_NOW
    rt.set_volume(voice, 0.25, 7).unwrap();
    rt.commit_changes(engine, 7).unwrap();
    assert_eq!(rt.requested_volume(voice).unwrap(), 0.25);
    assert_eq!(rt.volume(voice).unwrap(), 1.0);
    assert_eq!(
        rt.render_engine(engine, 1, |a, o| read_pcm(&pcm, a, o))
            .unwrap()
            .0,
        [0.5, 0.5]
    );

    // The documented callback volume and pitch changes are synchronous.
    rt.with_operation_context(true, |rt| {
        rt.set_volume(voice, 0.125, 0).unwrap();
        rt.set_frequency_ratio(voice, 0.5, 0).unwrap();
        // A deferred callback command and commit still wait for the next pass.
        rt.set_volume(voice, 0.375, 8).unwrap();
        rt.commit_changes(engine, 8).unwrap();
    });
    assert_eq!(rt.volume(voice).unwrap(), 0.125);
    assert_eq!(rt.frequency_ratio(voice).unwrap(), 0.5);
    assert_eq!(rt.requested_volume(voice).unwrap(), 0.375);
    assert_eq!(
        rt.render_engine(engine, 1, |a, o| read_pcm(&pcm, a, o))
            .unwrap()
            .0,
        [0.0625, 0.0625]
    );

    rt.end_processing_pass(engine).unwrap();
    // An ordinary call between passes cannot jump ahead of commands already
    // committed for the next pass.
    rt.set_volume(voice, 0.75, 0).unwrap();
    assert_eq!(rt.volume(voice).unwrap(), 0.125);
    assert_eq!(rt.requested_volume(voice).unwrap(), 0.75);
    assert!(rt.begin_processing_pass(engine).unwrap());
    assert_eq!(rt.volume(voice).unwrap(), 0.75);
    assert_eq!(
        rt.render_engine(engine, 1, |a, o| read_pcm(&pcm, a, o))
            .unwrap()
            .0,
        [0.375, 0.375]
    );
    rt.end_processing_pass(engine).unwrap();
}

#[test]
fn callback_stop_is_asynchronous_even_for_commit_now() {
    let (mut rt, engine, _) = setup(2);
    let samples = [16384; 4];
    let pcm = bytes(&samples);
    let voice = source(&mut rt, engine, 1, BASE, &samples);
    rt.start(voice, 0, 0).unwrap();
    assert!(rt.begin_processing_pass(engine).unwrap());
    rt.with_operation_context(true, |rt| rt.stop(voice, 0, 0).unwrap());
    // The remainder of the current pass is still audible.
    assert_eq!(
        rt.render_engine(engine, 1, |a, o| read_pcm(&pcm, a, o))
            .unwrap()
            .0,
        [0.5, 0.5]
    );
    rt.end_processing_pass(engine).unwrap();
    assert!(rt.begin_processing_pass(engine).unwrap());
    assert_eq!(
        rt.render_engine(engine, 1, |a, o| read_pcm(&pcm, a, o))
            .unwrap()
            .0,
        [0.0, 0.0]
    );
    assert_eq!(rt.state(voice, 0).unwrap().samples_played, 1);
    rt.end_processing_pass(engine).unwrap();
}

#[test]
fn stopping_engine_drains_next_pass_and_uncommitted_operations() {
    let (mut rt, engine, _) = setup(2);
    let voice = source(&mut rt, engine, 1, BASE, &[16384]);
    assert!(rt.begin_processing_pass(engine).unwrap());
    rt.set_volume(voice, 0.5, 0).unwrap();
    rt.set_volume(voice, 0.25, 7).unwrap();
    rt.commit_changes(engine, 7).unwrap();
    rt.set_volume(voice, 0.75, 8).unwrap();
    assert_eq!(rt.volume(voice).unwrap(), 1.0);
    rt.stop_engine(engine).unwrap();
    assert_eq!(rt.volume(voice).unwrap(), 0.75);
    assert!(!rt.begin_processing_pass(engine).unwrap());
    rt.set_volume(voice, 0.125, 9).unwrap();
    assert_eq!(rt.volume(voice).unwrap(), 0.125);
    rt.start_engine(engine).unwrap();
    assert!(rt.begin_processing_pass(engine).unwrap());
    assert_eq!(rt.volume(voice).unwrap(), 0.125);
    rt.end_processing_pass(engine).unwrap();
}

#[test]
fn next_pass_matrices_guard_routing_and_destroy_prunes_them() {
    let (mut rt, engine, master) = setup(2);
    let voice = source(&mut rt, engine, 1, BASE, &[16384]);
    assert!(rt.begin_processing_pass(engine).unwrap());
    rt.set_output_matrix(voice, Some(master), 1, 2, &[0.25, 0.75], 0)
        .unwrap();
    assert!(matches!(
        rt.set_output_voices(voice, None),
        Err(Error::InvalidCall(_))
    ));
    rt.set_volume(voice, 0.5, 7).unwrap();
    rt.destroy_voice(voice).unwrap();
    rt.end_processing_pass(engine).unwrap();
    assert!(rt.begin_processing_pass(engine).unwrap());
    rt.commit_changes(engine, 7).unwrap();
    rt.end_processing_pass(engine).unwrap();
    assert!(!rt.has_started_voices());
}

#[test]
fn deferred_start_keeps_the_engine_ready_for_next_pass() {
    let (mut rt, engine, _) = setup(2);
    let voice = source(&mut rt, engine, 1, BASE, &[16384]);
    assert!(rt.begin_processing_pass(engine).unwrap());
    rt.start(voice, 0, 0).unwrap();
    rt.end_processing_pass(engine).unwrap();
    assert!(rt.has_started_voices());
    assert!(rt.begin_processing_pass(engine).unwrap());
    let pcm = bytes(&[16384]);
    assert_eq!(
        rt.render_engine(engine, 1, |a, o| read_pcm(&pcm, a, o))
            .unwrap()
            .0,
        [0.5, 0.5]
    );
    rt.end_processing_pass(engine).unwrap();
    assert!(!rt.has_started_voices());
}

#[test]
fn terminal_adpcm_block_reads_only_present_bytes_and_pads_silence() {
    let (mut rt, engine, _) = setup(2);
    let format = WaveFormat {
        format: xenora_xaudio2::SampleFormat::MsAdpcm {
            samples_per_block: 32,
        },
        channels: 2,
        sample_rate: 48_000,
        block_align: 44,
    };
    let voice = rt
        .create_source_voice(engine, &format, 0, 2.0, 0, 0, 0)
        .unwrap();
    let mut full = [0u8; 44];
    // Predictor zero and zero residuals preserve each channel's seed.
    full[..14].copy_from_slice(&[0, 0, 16, 0, 16, 0, 0, 64, 0, 192, 0, 64, 0, 192]);
    let mut pcm = full.to_vec();
    pcm.extend_from_slice(&full[..43]);
    rt.submit_source_buffer(
        voice,
        &BufferDesc {
            flags: 0,
            audio_bytes: pcm.len() as u32,
            audio_data: BASE,
            play_begin: 0,
            play_length: 0,
            loop_begin: 0,
            loop_length: 0,
            loop_count: 0,
            context: 9,
        },
        0,
    )
    .unwrap();
    rt.start(voice, 0, 0).unwrap();
    let mut reads = Vec::new();
    let (output, events) = rt
        .render_engine(engine, 64, |address, output| {
            reads.push((address, output.len()));
            read_pcm(&pcm, address, output)
        })
        .unwrap();
    assert_eq!(reads, [(BASE, 44), (BASE + 44, 43)]);
    assert_eq!(&output[..126], &[0.5, -0.5].repeat(63));
    assert_eq!(&output[126..], &[0.0, 0.0]);
    assert!(events.contains(&(
        voice,
        ProcessingEvent::Playback(Event::BufferEnd { context: 9 })
    )));
    assert_eq!(rt.state(voice, 0).unwrap().samples_played, 64);
    assert_eq!(rt.state(voice, 0).unwrap().buffers_queued, 0);
}
