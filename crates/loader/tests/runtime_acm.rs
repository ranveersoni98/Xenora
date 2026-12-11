// SPDX-License-Identifier: GPL-3.0-or-later

//! Audio Compression Manager (`msacm32.dll`) through the guest import table.
//!
//! The G.711 expectations come from `tests/acm_oracle.py`, which derives them
//! from the ITU-T G.711 tables and never runs the Rust code. The ADPCM and
//! resampling checks use this service only, so they measure the loader path.

mod support;

use support::*;

const ACM: &str = "msacm32.dll";
const KERNEL32: &str = "kernel32.dll";

const IMPORTS: &[(&str, &str)] = &[
    (KERNEL32, "GetLastError"),
    (KERNEL32, "VirtualAlloc"),
    (ACM, "acmGetVersion"),
    (ACM, "acmMetrics"),
    (ACM, "acmFormatSuggest"),
    (ACM, "acmStreamOpen"),
    (ACM, "acmStreamClose"),
    (ACM, "acmStreamSize"),
    (ACM, "acmStreamPrepareHeader"),
    (ACM, "acmStreamUnprepareHeader"),
    (ACM, "acmStreamConvert"),
    (ACM, "acmDriverOpen"),
    (ACM, "acmDriverClose"),
    (ACM, "acmDriverAdd"),
    (ACM, "acmDriverDetails"),
    (ACM, "acmDriverPriority"),
    (ACM, "acmDriverRemove"),
    (ACM, "acmFormatDetails"),
    (ACM, "acmFilterDetails"),
    (ACM, "acmFormatTagEnum"),
    (ACM, "acmFilterEnum"),
];

const FORMAT_SOURCE: u64 = SCRATCH;
const FORMAT_DEST: u64 = SCRATCH + 0x40;
const HEADER: u64 = SCRATCH + 0x80;
const HANDLE_OUT: u64 = SCRATCH + 0x160;
const SIZE_OUT: u64 = SCRATCH + 0x168;
const SOURCE_OFFSET: u64 = 0;
const DEST_OFFSET: u64 = 0x1_0000;

/// A guest block for the audio buffers, returned as (source, destination).
fn buffers(guest: &mut Guest) -> (u64, u64) {
    let block = guest.call("VirtualAlloc", &[0, 0x2_0000, 0x3000, 4]);
    assert_ne!(block, 0);
    (block + SOURCE_OFFSET, block + DEST_OFFSET)
}
const SUGGESTED: u64 = SCRATCH + 0x1C0;

const WAVE_FORMAT_PCM: u16 = 1;
const WAVE_FORMAT_ALAW: u16 = 0x0006;
const WAVE_FORMAT_MULAW: u16 = 0x0007;
const WAVE_FORMAT_IMA_ADPCM: u16 = 0x0011;
const MMSYSERR_NOERROR: u64 = 0;
const ACMSTREAMHEADER_SIZE: u32 = 144;

const VECTORS: &str = include_str!("vectors/acm_g711.txt");

/// The service keeps one process-wide stream table, so the tests take turns.
static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn serial() -> std::sync::MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(|error| error.into_inner())
}

fn write_format(
    memory: &mut xenora_loader::memory::GuestMemory,
    address: u64,
    tag: u16,
    channels: u16,
    rate: u32,
    block_align: u16,
    bits: u16,
) {
    memory.write_u16(address, tag).unwrap();
    memory.write_u16(address + 2, channels).unwrap();
    memory.write_u32(address + 4, rate).unwrap();
    memory
        .write_u32(address + 8, rate * u32::from(block_align))
        .unwrap();
    memory.write_u16(address + 12, block_align).unwrap();
    memory.write_u16(address + 14, bits).unwrap();
    memory.write_u16(address + 16, 0).unwrap();
}

fn open_stream(guest: &mut Guest) -> u64 {
    open_stream_between(guest, FORMAT_SOURCE, FORMAT_DEST)
}

fn open_stream_between(guest: &mut Guest, source: u64, dest: u64) -> u64 {
    guest.memory.write_bytes(HANDLE_OUT, &[0; 8]).unwrap();
    let result = guest.call("acmStreamOpen", &[HANDLE_OUT, source, dest, 0, 0, 0, 0]);
    assert_eq!(result, MMSYSERR_NOERROR);
    guest.u64_at(HANDLE_OUT)
}

fn prepare(
    guest: &mut Guest,
    handle: u64,
    source: u64,
    dest: u64,
    source_bytes: u32,
    dest_bytes: u32,
) {
    guest
        .memory
        .write_bytes(HEADER, &[0; ACMSTREAMHEADER_SIZE as usize])
        .unwrap();
    guest
        .memory
        .write_u32(HEADER, ACMSTREAMHEADER_SIZE)
        .unwrap();
    guest.memory.write_u64(HEADER + 16, source).unwrap();
    guest.memory.write_u32(HEADER + 24, source_bytes).unwrap();
    guest.memory.write_u64(HEADER + 40, dest).unwrap();
    guest.memory.write_u32(HEADER + 48, dest_bytes).unwrap();
    let result = guest.call(
        "acmStreamPrepareHeader",
        &[handle, HEADER, u64::from(ACMSTREAMHEADER_SIZE), 0],
    );
    assert_eq!(result, MMSYSERR_NOERROR);
}

fn convert(
    guest: &mut Guest,
    handle: u64,
    source: u64,
    dest: u64,
    source_bytes: u32,
    dest_bytes: u32,
) -> u32 {
    prepare(guest, handle, source, dest, source_bytes, dest_bytes);
    let result = guest.call("acmStreamConvert", &[handle, HEADER, 0]);
    assert_eq!(result, MMSYSERR_NOERROR);
    guest.u32_at(HEADER + 52)
}

fn oracle_lines(kind: &str) -> Vec<(u8, i16)> {
    VECTORS
        .lines()
        .filter(|line| !line.starts_with('#'))
        .filter_map(|line| {
            let mut parts = line.split_whitespace();
            if parts.next()? != kind {
                return None;
            }
            let code = parts.next()?.parse().ok()?;
            let sample = parts.next()?.parse().ok()?;
            Some((code, sample))
        })
        .collect()
}

fn companded_matches_the_oracle(tag: u16, kind: &str) {
    let vectors = oracle_lines(kind);
    let mut guest = Guest::new(IMPORTS, &[]);
    let (source, dest) = buffers(&mut guest);
    write_format(&mut guest.memory, FORMAT_SOURCE, tag, 1, 8000, 1, 8);
    write_format(
        &mut guest.memory,
        FORMAT_DEST,
        WAVE_FORMAT_PCM,
        1,
        8000,
        2,
        16,
    );
    let handle = open_stream(&mut guest);
    let codes: Vec<u8> = vectors.iter().map(|(code, _)| *code).collect();
    guest.memory.write_bytes(source, &codes).unwrap();
    let written = convert(&mut guest, handle, source, dest, codes.len() as u32, 256);
    assert_eq!(written as usize, codes.len() * 2);
    for (index, (_, expected)) in vectors.iter().enumerate() {
        let actual = guest.u16_at(dest + 2 * index as u64) as i16;
        assert_eq!(
            actual, *expected,
            "{kind} code {} decoded to {actual}",
            index
        );
    }
    assert_eq!(guest.call("acmStreamClose", &[handle, 0]), MMSYSERR_NOERROR);
}

#[test]
fn mulaw_to_pcm_matches_the_python_oracle() {
    let _serial = serial();
    companded_matches_the_oracle(WAVE_FORMAT_MULAW, "mulaw");
}

#[test]
fn alaw_to_pcm_matches_the_python_oracle() {
    let _serial = serial();
    companded_matches_the_oracle(WAVE_FORMAT_ALAW, "alaw");
}

#[test]
fn ima_stereo_split_conversion_equals_one_call() {
    let _serial = serial();
    const FRAMES_PER_BLOCK: usize = 1 + (512 - 8) * 2 / 2;
    const BLOCKS: usize = 3;
    let frames = FRAMES_PER_BLOCK * BLOCKS;
    let samples: Vec<i16> = (0..frames * 2)
        .map(|index| ((index as f64 * 0.09).sin() * 12_000.0) as i16)
        .collect();
    let mut pcm = vec![0u8; samples.len() * 2];
    for (index, sample) in samples.iter().enumerate() {
        pcm[2 * index..2 * index + 2].copy_from_slice(&sample.to_le_bytes());
    }

    let mut guest = Guest::new(IMPORTS, &[]);
    let (source, dest) = buffers(&mut guest);
    // PCM 16-bit stereo to IMA ADPCM stereo.
    write_format(
        &mut guest.memory,
        FORMAT_SOURCE,
        WAVE_FORMAT_PCM,
        2,
        8000,
        4,
        16,
    );
    write_format(
        &mut guest.memory,
        FORMAT_DEST,
        WAVE_FORMAT_IMA_ADPCM,
        2,
        8000,
        512,
        4,
    );
    let encoder = open_stream(&mut guest);
    guest.memory.write_bytes(source, &pcm).unwrap();
    let encoded_bytes = convert(&mut guest, encoder, source, dest, pcm.len() as u32, 2048);
    assert_eq!(encoded_bytes as usize, BLOCKS * 512);
    let mut encoded = vec![0u8; encoded_bytes as usize];
    guest.memory.read_bytes(dest, &mut encoded).unwrap();
    assert_eq!(
        guest.call("acmStreamClose", &[encoder, 0]),
        MMSYSERR_NOERROR
    );

    // Decode the whole block stream in one call, then block by block.
    write_format(
        &mut guest.memory,
        FORMAT_SOURCE,
        WAVE_FORMAT_IMA_ADPCM,
        2,
        8000,
        512,
        4,
    );
    write_format(
        &mut guest.memory,
        FORMAT_DEST,
        WAVE_FORMAT_PCM,
        2,
        8000,
        4,
        16,
    );
    let whole = open_stream(&mut guest);
    guest.memory.write_bytes(source, &encoded).unwrap();
    let whole_bytes = convert(&mut guest, whole, source, dest, encoded.len() as u32, 8192);
    assert_eq!(whole_bytes as usize, frames * 4);
    let mut expected = vec![0u8; whole_bytes as usize];
    guest.memory.read_bytes(dest, &mut expected).unwrap();
    assert_eq!(guest.call("acmStreamClose", &[whole, 0]), MMSYSERR_NOERROR);

    let split = open_stream(&mut guest);
    let mut collected = Vec::new();
    for block in 0..BLOCKS {
        let start = block * 512;
        guest
            .memory
            .write_bytes(source, &encoded[start..start + 512])
            .unwrap();
        let written = convert(&mut guest, split, source, dest, 512, 8192);
        assert_eq!(written as usize, FRAMES_PER_BLOCK * 4);
        let mut part = vec![0u8; written as usize];
        guest.memory.read_bytes(dest, &mut part).unwrap();
        collected.extend(part);
    }
    assert_eq!(collected, expected);
    assert_eq!(guest.call("acmStreamClose", &[split, 0]), MMSYSERR_NOERROR);
}

#[test]
fn pcm_resampling_keeps_the_tone_above_the_crate_threshold() {
    let _serial = serial();
    const FRAMES: usize = 1024;
    const FREQUENCY: f64 = 1000.0;
    let samples: Vec<i16> = (0..FRAMES)
        .map(|index| {
            (0.5 * (2.0 * std::f64::consts::PI * FREQUENCY * index as f64 / 44_100.0).sin()
                * 32_767.0) as i16
        })
        .collect();
    let mut pcm = vec![0u8; FRAMES * 2];
    for (index, sample) in samples.iter().enumerate() {
        pcm[2 * index..2 * index + 2].copy_from_slice(&sample.to_le_bytes());
    }

    let mut guest = Guest::new(IMPORTS, &[]);
    let (source, dest) = buffers(&mut guest);
    write_format(
        &mut guest.memory,
        FORMAT_SOURCE,
        WAVE_FORMAT_PCM,
        1,
        44_100,
        2,
        16,
    );
    write_format(
        &mut guest.memory,
        FORMAT_DEST,
        WAVE_FORMAT_PCM,
        1,
        48_000,
        2,
        16,
    );
    let handle = open_stream(&mut guest);
    guest.memory.write_bytes(source, &pcm).unwrap();
    let written = convert(&mut guest, handle, source, dest, pcm.len() as u32, 4096);
    assert!(written > 0);
    let mut output = vec![0u8; written as usize];
    guest.memory.read_bytes(dest, &mut output).unwrap();
    let frames = output.len() / 2;
    assert!(frames > 1000, "only {frames} frames");
    let mut signal = 0.0f64;
    let mut noise = 0.0f64;
    for index in 64..frames - 64 {
        let value =
            i16::from_le_bytes([output[2 * index], output[2 * index + 1]]) as f64 / 32_768.0;
        let ideal = 0.5 * (2.0 * std::f64::consts::PI * FREQUENCY * index as f64 / 48_000.0).sin();
        signal += ideal * ideal;
        let delta = value - ideal;
        noise += delta * delta;
    }
    let snr = 10.0 * (signal / noise).log10();
    println!("44.1 kHz to 48 kHz SNR: {snr:.2} dB");
    assert!(snr > 45.0, "SNR fell to {snr:.2} dB");
    assert_eq!(guest.call("acmStreamClose", &[handle, 0]), MMSYSERR_NOERROR);
}

#[test]
fn format_suggestion_answers_sixteen_bit_pcm() {
    let _serial = serial();
    let mut guest = Guest::new(IMPORTS, &[]);
    write_format(
        &mut guest.memory,
        FORMAT_SOURCE,
        WAVE_FORMAT_MULAW,
        1,
        8000,
        1,
        8,
    );
    guest.memory.write_bytes(SUGGESTED, &[0; 40]).unwrap();
    let result = guest.call("acmFormatSuggest", &[FORMAT_SOURCE, SUGGESTED, 40, 0]);
    assert_eq!(result, MMSYSERR_NOERROR);
    assert_eq!(guest.u16_at(SUGGESTED), WAVE_FORMAT_PCM);
    assert_eq!(guest.u16_at(SUGGESTED + 2), 1);
    assert_eq!(guest.u32_at(SUGGESTED + 4), 8000);
    assert_eq!(guest.u16_at(SUGGESTED + 14), 16);

    // The one built-in driver opens and closes.
    guest.memory.write_bytes(HANDLE_OUT, &[0; 8]).unwrap();
    assert_eq!(
        guest.call("acmDriverOpen", &[HANDLE_OUT, 0, 0]),
        MMSYSERR_NOERROR
    );
    let driver = guest.u64_at(HANDLE_OUT);
    assert_eq!(guest.call("acmDriverClose", &[driver, 0]), MMSYSERR_NOERROR);

    // The version and the stream size answers are documented constants.
    assert_eq!(guest.call("acmGetVersion", &[]), 0x0400_0000);
    assert_eq!(
        guest.call("acmMetrics", &[0, 50, SIZE_OUT]),
        MMSYSERR_NOERROR
    );
    assert_eq!(guest.u32_at(SIZE_OUT), 40);
    assert_eq!(guest.u32_at(SIZE_OUT), 40);

    // A stream of µ-Law to PCM answers its destination size.
    write_format(
        &mut guest.memory,
        FORMAT_DEST,
        WAVE_FORMAT_PCM,
        1,
        8000,
        2,
        16,
    );
    let handle = open_stream(&mut guest);
    assert_eq!(
        guest.call("acmStreamSize", &[handle, 64, SIZE_OUT, 0]),
        MMSYSERR_NOERROR
    );
    assert_eq!(guest.u32_at(SIZE_OUT), 128);
    assert_eq!(guest.call("acmStreamClose", &[handle, 0]), MMSYSERR_NOERROR);
    assert_eq!(guest.call("acmStreamClose", &[handle, 0]), 5);
}

const WAVE_FORMAT_IEEE_FLOAT: u16 = 0x0003;
const WAVE_FORMAT_EXTENSIBLE: u16 = 0xFFFE;
const KSDATAFORMAT_SUBTYPE_PCM: [u8; 16] = [
    0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71,
];

/// A `WAVEFORMATEXTENSIBLE` with the PCM subformat and a stereo speaker mask.
fn write_extensible(
    memory: &mut xenora_loader::memory::GuestMemory,
    address: u64,
    channels: u16,
    rate: u32,
    bits: u16,
) {
    let align = channels * (bits / 8);
    memory.write_u16(address, WAVE_FORMAT_EXTENSIBLE).unwrap();
    memory.write_u16(address + 2, channels).unwrap();
    memory.write_u32(address + 4, rate).unwrap();
    memory
        .write_u32(address + 8, rate * u32::from(align))
        .unwrap();
    memory.write_u16(address + 12, align).unwrap();
    memory.write_u16(address + 14, bits).unwrap();
    memory.write_u16(address + 16, 22).unwrap();
    memory.write_u16(address + 18, bits).unwrap();
    memory.write_u32(address + 20, 0x3).unwrap();
    memory
        .write_bytes(address + 24, &KSDATAFORMAT_SUBTYPE_PCM)
        .unwrap();
}

#[test]
fn extensible_pcm_and_ieee_float_convert_both_ways() {
    let _serial = serial();
    let mut guest = Guest::new(IMPORTS, &[]);
    let (source, dest) = buffers(&mut guest);
    write_extensible(&mut guest.memory, FORMAT_SOURCE, 2, 48_000, 16);
    write_format(
        &mut guest.memory,
        FORMAT_DEST,
        WAVE_FORMAT_IEEE_FLOAT,
        2,
        48_000,
        8,
        32,
    );
    let to_float = open_stream(&mut guest);
    let samples: [i16; 4] = [16_384, -16_384, 8_192, -8_192];
    let mut bytes = vec![0u8; samples.len() * 2];
    for (index, sample) in samples.iter().enumerate() {
        bytes[2 * index..2 * index + 2].copy_from_slice(&sample.to_le_bytes());
    }
    guest.memory.write_bytes(source, &bytes).unwrap();
    let written = convert(
        &mut guest,
        to_float,
        source,
        dest,
        bytes.len() as u32,
        0x1000,
    );
    assert_eq!(written as usize, samples.len() * 4);
    let mut floats = vec![0u8; written as usize];
    guest.memory.read_bytes(dest, &mut floats).unwrap();
    for (index, sample) in samples.iter().enumerate() {
        let value = f32::from_le_bytes([
            floats[4 * index],
            floats[4 * index + 1],
            floats[4 * index + 2],
            floats[4 * index + 3],
        ]);
        assert!(
            (value - f32::from(*sample) / 32_768.0).abs() < 1e-6,
            "float sample {index} was {value}"
        );
    }

    // The same bytes in the other direction return the original samples.
    write_format(
        &mut guest.memory,
        FORMAT_SOURCE,
        WAVE_FORMAT_IEEE_FLOAT,
        2,
        48_000,
        8,
        32,
    );
    write_extensible(&mut guest.memory, FORMAT_DEST, 2, 48_000, 16);
    let to_pcm = open_stream(&mut guest);
    guest.memory.write_bytes(source, &floats).unwrap();
    let back = convert(
        &mut guest,
        to_pcm,
        source,
        dest,
        floats.len() as u32,
        0x1000,
    );
    assert_eq!(back as usize, bytes.len());
    let mut pcm = vec![0u8; back as usize];
    guest.memory.read_bytes(dest, &mut pcm).unwrap();
    for (index, sample) in samples.iter().enumerate() {
        let value = i16::from_le_bytes([pcm[2 * index], pcm[2 * index + 1]]);
        assert_eq!(value, *sample, "sample {index}");
    }

    // Prepare and unprepare follow the documented status flags.
    assert_eq!(
        guest.call("acmStreamUnprepareHeader", &[to_pcm, HEADER, 144, 0]),
        MMSYSERR_NOERROR
    );
    assert_eq!(
        guest.call("acmStreamUnprepareHeader", &[to_pcm, HEADER, 144, 0]),
        514
    );
    assert_eq!(
        guest.call("acmStreamClose", &[to_float, 0]),
        MMSYSERR_NOERROR
    );
    assert_eq!(guest.call("acmStreamClose", &[to_pcm, 0]), MMSYSERR_NOERROR);
}

#[test]
fn stream_size_matches_what_conversion_produces() {
    let _serial = serial();
    let mut guest = Guest::new(IMPORTS, &[]);
    let (source, dest) = buffers(&mut guest);
    write_format(
        &mut guest.memory,
        FORMAT_SOURCE,
        WAVE_FORMAT_MULAW,
        1,
        8000,
        1,
        8,
    );
    write_format(
        &mut guest.memory,
        FORMAT_DEST,
        WAVE_FORMAT_PCM,
        1,
        8000,
        2,
        16,
    );
    let handle = open_stream(&mut guest);
    let codes: Vec<u8> = (0..64u8).map(|code| code.wrapping_mul(3)).collect();
    assert_eq!(
        guest.call("acmStreamSize", &[handle, 64, SIZE_OUT, 0]),
        MMSYSERR_NOERROR
    );
    let expected = guest.u32_at(SIZE_OUT);
    guest.memory.write_bytes(source, &codes).unwrap();
    let written = convert(
        &mut guest,
        handle,
        source,
        dest,
        codes.len() as u32,
        expected,
    );
    assert_eq!(written, expected);
    assert_eq!(guest.call("acmStreamClose", &[handle, 0]), MMSYSERR_NOERROR);
}

const WAVE_FORMAT_ADPCM: u16 = 0x0002;

#[test]
fn microsoft_adpcm_round_trips_through_the_stream() {
    let _serial = serial();
    const FRAMES: usize = 500;
    let mut guest = Guest::new(IMPORTS, &[]);
    let (source, dest) = buffers(&mut guest);
    let samples: Vec<i16> = (0..FRAMES)
        .map(|index| ((index as f64 * 0.05).sin() * 10_000.0) as i16)
        .collect();
    let mut pcm = vec![0u8; FRAMES * 2];
    for (index, sample) in samples.iter().enumerate() {
        pcm[2 * index..2 * index + 2].copy_from_slice(&sample.to_le_bytes());
    }

    // Microsoft ADPCM needs its coefficient table in the format extra bytes.
    write_format(
        &mut guest.memory,
        FORMAT_SOURCE,
        WAVE_FORMAT_PCM,
        1,
        8000,
        2,
        16,
    );
    write_format(
        &mut guest.memory,
        FORMAT_DEST,
        WAVE_FORMAT_ADPCM,
        1,
        8000,
        256,
        4,
    );
    guest.memory.write_u16(FORMAT_DEST + 16, 32).unwrap();
    guest.memory.write_u16(FORMAT_DEST + 18, 500).unwrap();
    guest.memory.write_u16(FORMAT_DEST + 20, 7).unwrap();
    let coefficients: [[i16; 2]; 7] = [
        [256, 0],
        [512, -256],
        [0, 0],
        [192, 64],
        [240, 0],
        [460, -208],
        [392, -232],
    ];
    for (index, pair) in coefficients.iter().enumerate() {
        let at = FORMAT_DEST + 22 + 4 * index as u64;
        guest.memory.write_u16(at, pair[0] as u16).unwrap();
        guest.memory.write_u16(at + 2, pair[1] as u16).unwrap();
    }
    let encoder = open_stream(&mut guest);
    guest.memory.write_bytes(source, &pcm).unwrap();
    let encoded = convert(&mut guest, encoder, source, dest, pcm.len() as u32, 4096);
    assert_eq!(encoded, 256);
    let mut block = vec![0u8; encoded as usize];
    guest.memory.read_bytes(dest, &mut block).unwrap();
    assert_eq!(
        guest.call("acmStreamClose", &[encoder, 0]),
        MMSYSERR_NOERROR
    );

    write_format(
        &mut guest.memory,
        FORMAT_SOURCE,
        WAVE_FORMAT_ADPCM,
        1,
        8000,
        256,
        4,
    );
    write_format(
        &mut guest.memory,
        FORMAT_DEST,
        WAVE_FORMAT_PCM,
        1,
        8000,
        2,
        16,
    );
    let decoder = open_stream(&mut guest);
    guest.memory.write_bytes(source, &block).unwrap();
    let decoded = convert(&mut guest, decoder, source, dest, encoded, 4096);
    assert_eq!(decoded as usize, FRAMES * 2);
    let mut output = vec![0u8; decoded as usize];
    guest.memory.read_bytes(dest, &mut output).unwrap();
    let mut signal = 0.0f64;
    let mut noise = 0.0f64;
    for (index, sample) in samples.iter().enumerate() {
        let value = i16::from_le_bytes([output[2 * index], output[2 * index + 1]]);
        signal += f64::from(*sample) * f64::from(*sample);
        let delta = f64::from(value) - f64::from(*sample);
        noise += delta * delta;
    }
    let snr = 10.0 * (signal / noise.max(1.0)).log10();
    println!("Microsoft ADPCM mono SNR: {snr:.2} dB");
    assert!(snr > 10.0, "SNR fell to {snr:.2} dB");
    assert_eq!(
        guest.call("acmStreamClose", &[decoder, 0]),
        MMSYSERR_NOERROR
    );
}

/// `WAVE_FORMAT_CS_IMAADPCM` from `mmreg.h`: the Crystal Semiconductor IMA
/// ADPCM tag, which carries IMA/DVI blocks. The campaign names it
/// `WAVE_FORMAT_IMS`; `mmreg.h` calls it `WAVE_FORMAT_CS_IMAADPCM`.
const WAVE_FORMAT_CS_IMAADPCM: u16 = 0x0039;
const MMSYSERR_NOTSUPPORTED: u64 = 8;
const MMSYSERR_INVALFORMAT: u64 = 13;
const ACM_FORMATSUGGESTF_WFORMATTAG: u64 = 0x0001_0000;
const ACM_FORMATSUGGESTF_NCHANNELS: u64 = 0x0002_0000;
const ACM_FORMATSUGGESTF_NSAMPLESPERSEC: u64 = 0x0004_0000;
const IMA_BLOCK: usize = 256;
const IMA_FRAMES_PER_BLOCK: usize = 505;
const IMA_VECTORS: &str = include_str!("vectors/acm_ima.txt");

fn ima_vector(kind: &str) -> String {
    IMA_VECTORS
        .lines()
        .filter(|line| !line.starts_with('#'))
        .find_map(|line| {
            let (name, values) = line.split_once(' ')?;
            (name == kind).then(|| values.to_string())
        })
        .unwrap_or_else(|| panic!("no {kind} line in the IMA vector file"))
}

fn ima_samples(kind: &str) -> Vec<i16> {
    ima_vector(kind)
        .split_whitespace()
        .map(|value| value.parse().expect("an i16 sample"))
        .collect()
}

fn ima_block_bytes(kind: &str) -> Vec<u8> {
    let hex = ima_vector(kind);
    (0..hex.len() / 2)
        .map(|index| u8::from_str_radix(&hex[2 * index..2 * index + 2], 16).expect("hex"))
        .collect()
}

#[test]
fn cs_ima_adpcm_tag_negotiates_and_converts_block_aligned() {
    let _serial = serial();
    let mut guest = Guest::new(IMPORTS, &[]);
    let (source, dest) = buffers(&mut guest);

    // Three blocks of a sine, written as 16-bit PCM for the encoder.
    let mut pcm = Vec::new();
    for frame in 0..3 * IMA_FRAMES_PER_BLOCK {
        let value =
            (12_000.0 * (2.0 * std::f64::consts::PI * 440.0 * frame as f64 / 8000.0).sin()) as i16;
        pcm.extend_from_slice(&value.to_le_bytes());
    }
    write_format(
        &mut guest.memory,
        FORMAT_SOURCE,
        WAVE_FORMAT_PCM,
        1,
        8000,
        2,
        16,
    );

    // acmFormatSuggest negotiates the IMA tag the caller asks for.
    guest.memory.write_bytes(SUGGESTED, &[0; 40]).unwrap();
    guest
        .memory
        .write_u16(SUGGESTED, WAVE_FORMAT_CS_IMAADPCM)
        .unwrap();
    guest.memory.write_u16(SUGGESTED + 2, 1).unwrap();
    guest.memory.write_u32(SUGGESTED + 4, 8000).unwrap();
    let flags = ACM_FORMATSUGGESTF_WFORMATTAG
        | ACM_FORMATSUGGESTF_NCHANNELS
        | ACM_FORMATSUGGESTF_NSAMPLESPERSEC;
    assert_eq!(
        guest.call("acmFormatSuggest", &[FORMAT_SOURCE, SUGGESTED, 40, flags]),
        MMSYSERR_NOERROR
    );
    assert_eq!(guest.u16_at(SUGGESTED), WAVE_FORMAT_CS_IMAADPCM);
    assert_eq!(guest.u16_at(SUGGESTED + 2), 1, "channels");
    assert_eq!(guest.u32_at(SUGGESTED + 4), 8000, "rate");
    assert_eq!(
        guest.u16_at(SUGGESTED + 12),
        IMA_BLOCK as u16,
        "block align"
    );
    assert_eq!(guest.u16_at(SUGGESTED + 14), 4, "bits per sample");
    assert_eq!(guest.u16_at(SUGGESTED + 16), 2, "extra bytes");
    assert_eq!(
        guest.u16_at(SUGGESTED + 18),
        IMA_FRAMES_PER_BLOCK as u16,
        "samples per block"
    );

    // A tag no codec provides answers MMSYSERR_NOTSUPPORTED.
    let mut unknown = [0u8; 18];
    unknown[0..2].copy_from_slice(&0x0055u16.to_le_bytes());
    guest.memory.write_bytes(SUGGESTED, &unknown).unwrap();
    assert_eq!(
        guest.call(
            "acmFormatSuggest",
            &[FORMAT_SOURCE, SUGGESTED, 40, ACM_FORMATSUGGESTF_WFORMATTAG]
        ),
        MMSYSERR_NOTSUPPORTED
    );

    // A block that is too small to hold one IMA group is an invalid format.
    guest.memory.write_bytes(SUGGESTED, &[0; 18]).unwrap();
    write_format(
        &mut guest.memory,
        SUGGESTED,
        WAVE_FORMAT_CS_IMAADPCM,
        1,
        8000,
        2,
        4,
    );
    guest.memory.write_bytes(HANDLE_OUT, &[0; 8]).unwrap();
    assert_eq!(
        guest.call(
            "acmStreamOpen",
            &[HANDLE_OUT, FORMAT_SOURCE, SUGGESTED, 0, 0, 0, 0]
        ),
        MMSYSERR_INVALFORMAT
    );

    // Rebuild the negotiated header the service itself produced.
    write_format(
        &mut guest.memory,
        FORMAT_DEST,
        WAVE_FORMAT_CS_IMAADPCM,
        1,
        8000,
        IMA_BLOCK as u16,
        4,
    );
    guest.memory.write_u16(FORMAT_DEST + 16, 2).unwrap();
    guest
        .memory
        .write_u16(FORMAT_DEST + 18, IMA_FRAMES_PER_BLOCK as u16)
        .unwrap();
    let encoder = open_stream(&mut guest);
    assert_eq!(
        guest.call("acmStreamSize", &[encoder, pcm.len() as u64, SIZE_OUT, 0]),
        MMSYSERR_NOERROR
    );
    assert_eq!(guest.u32_at(SIZE_OUT), (3 * IMA_BLOCK) as u32);

    guest.memory.write_bytes(source, &pcm).unwrap();
    let whole = convert(
        &mut guest,
        encoder,
        source,
        dest,
        pcm.len() as u32,
        (3 * IMA_BLOCK) as u32,
    );
    assert_eq!(whole, (3 * IMA_BLOCK) as u32);
    let mut encoded = vec![0u8; whole as usize];
    guest.memory.read_bytes(dest, &mut encoded).unwrap();

    // The same three blocks, each encoded in its own call, give the same bytes.
    let split = open_stream(&mut guest);
    let mut split_bytes = Vec::new();
    for block in 0..3u64 {
        let written = convert(
            &mut guest,
            split,
            source + block * IMA_FRAMES_PER_BLOCK as u64 * 2,
            dest + block * IMA_BLOCK as u64,
            (IMA_FRAMES_PER_BLOCK * 2) as u32,
            IMA_BLOCK as u32,
        );
        assert_eq!(written, IMA_BLOCK as u32, "block {block}");
        let mut piece = vec![0u8; written as usize];
        guest
            .memory
            .read_bytes(dest + block * IMA_BLOCK as u64, &mut piece)
            .unwrap();
        split_bytes.extend_from_slice(&piece);
    }
    assert_eq!(split_bytes, encoded, "split encoding differs from one call");
    assert_eq!(guest.call("acmStreamClose", &[split, 0]), MMSYSERR_NOERROR);

    // Decoding the encoded stream returns the encoded samples in one call and
    // in three block-aligned calls.
    write_format(
        &mut guest.memory,
        FORMAT_SOURCE,
        WAVE_FORMAT_CS_IMAADPCM,
        1,
        8000,
        IMA_BLOCK as u16,
        4,
    );
    guest.memory.write_u16(FORMAT_SOURCE + 16, 2).unwrap();
    guest
        .memory
        .write_u16(FORMAT_SOURCE + 18, IMA_FRAMES_PER_BLOCK as u16)
        .unwrap();
    write_format(
        &mut guest.memory,
        FORMAT_DEST,
        WAVE_FORMAT_PCM,
        1,
        8000,
        2,
        16,
    );
    let decoder = open_stream(&mut guest);
    guest.memory.write_bytes(source, &encoded).unwrap();
    let decoded = convert(
        &mut guest,
        decoder,
        source,
        dest,
        encoded.len() as u32,
        (3 * IMA_FRAMES_PER_BLOCK * 2) as u32,
    );
    assert_eq!(decoded, (3 * IMA_FRAMES_PER_BLOCK * 2) as u32);
    let mut whole_pcm = vec![0u8; decoded as usize];
    guest.memory.read_bytes(dest, &mut whole_pcm).unwrap();

    let split_decode = open_stream(&mut guest);
    let mut split_pcm = Vec::new();
    for block in 0..3u64 {
        let written = convert(
            &mut guest,
            split_decode,
            source + block * IMA_BLOCK as u64,
            dest + block * IMA_FRAMES_PER_BLOCK as u64 * 2,
            IMA_BLOCK as u32,
            (IMA_FRAMES_PER_BLOCK * 2) as u32,
        );
        assert_eq!(written, (IMA_FRAMES_PER_BLOCK * 2) as u32, "block {block}");
        let mut piece = vec![0u8; written as usize];
        guest
            .memory
            .read_bytes(dest + block * IMA_FRAMES_PER_BLOCK as u64 * 2, &mut piece)
            .unwrap();
        split_pcm.extend_from_slice(&piece);
    }
    assert_eq!(split_pcm, whole_pcm, "split decoding differs from one call");
    assert_eq!(
        guest.call("acmStreamClose", &[split_decode, 0]),
        MMSYSERR_NOERROR
    );

    // The Python oracle's own block, decoded here, matches its own PCM.
    let oracle_block = ima_block_bytes("block");
    let oracle_pcm = ima_samples("decoded");
    assert_eq!(ima_block_bytes("block").len(), IMA_BLOCK);
    let oracle_handle = open_stream(&mut guest);
    guest.memory.write_bytes(source, &oracle_block).unwrap();
    let oracle_bytes = convert(
        &mut guest,
        oracle_handle,
        source,
        dest,
        IMA_BLOCK as u32,
        (IMA_FRAMES_PER_BLOCK * 2) as u32,
    );
    assert_eq!(oracle_bytes as usize, oracle_pcm.len() * 2);
    for (index, expected) in oracle_pcm.iter().enumerate() {
        let actual = guest.u16_at(dest + 2 * index as u64) as i16;
        assert_eq!(*expected, actual, "oracle sample {index}");
    }
    // A block whose header starts at a non-zero step index also matches the
    // Python decoder, so the header index is honoured.
    let shifted_block = ima_block_bytes("blockshifted");
    let shifted_pcm = ima_samples("decodedshifted");
    guest.memory.write_bytes(source, &shifted_block).unwrap();
    let shifted_bytes = convert(
        &mut guest,
        oracle_handle,
        source,
        dest,
        IMA_BLOCK as u32,
        (IMA_FRAMES_PER_BLOCK * 2) as u32,
    );
    assert_eq!(shifted_bytes as usize, shifted_pcm.len() * 2);
    for (index, expected) in shifted_pcm.iter().enumerate() {
        let actual = guest.u16_at(dest + 2 * index as u64) as i16;
        assert_eq!(*expected, actual, "shifted oracle sample {index}");
    }

    // The crate's encoder stores the first sample and a step index from 0 to
    // 88 in the header, and its own round trip recovers the input.
    let oracle_source = ima_samples("source");
    let mut oracle_pcm_bytes = Vec::new();
    for sample in &oracle_source {
        oracle_pcm_bytes.extend_from_slice(&sample.to_le_bytes());
    }
    write_format(
        &mut guest.memory,
        FORMAT_SOURCE,
        WAVE_FORMAT_PCM,
        1,
        8000,
        2,
        16,
    );
    write_format(
        &mut guest.memory,
        FORMAT_DEST,
        WAVE_FORMAT_CS_IMAADPCM,
        1,
        8000,
        IMA_BLOCK as u16,
        4,
    );
    guest.memory.write_u16(FORMAT_DEST + 16, 2).unwrap();
    guest
        .memory
        .write_u16(FORMAT_DEST + 18, IMA_FRAMES_PER_BLOCK as u16)
        .unwrap();
    let oracle_encoder = open_stream(&mut guest);
    guest.memory.write_bytes(source, &oracle_pcm_bytes).unwrap();
    let oracle_written = convert(
        &mut guest,
        oracle_encoder,
        source,
        dest,
        oracle_pcm_bytes.len() as u32,
        IMA_BLOCK as u32,
    );
    assert_eq!(oracle_written, IMA_BLOCK as u32);
    let mut oracle_encoded = vec![0u8; oracle_written as usize];
    guest.memory.read_bytes(dest, &mut oracle_encoded).unwrap();
    let mut header = [0u8; 4];
    guest.memory.read_bytes(dest, &mut header).unwrap();
    assert_eq!(
        i16::from_le_bytes([header[0], header[1]]),
        oracle_source[0],
        "the block header stores the first sample"
    );
    assert!(header[2] <= 88, "the step index stays inside the table");

    write_format(
        &mut guest.memory,
        FORMAT_SOURCE,
        WAVE_FORMAT_CS_IMAADPCM,
        1,
        8000,
        IMA_BLOCK as u16,
        4,
    );
    guest.memory.write_u16(FORMAT_SOURCE + 16, 2).unwrap();
    guest
        .memory
        .write_u16(FORMAT_SOURCE + 18, IMA_FRAMES_PER_BLOCK as u16)
        .unwrap();
    write_format(
        &mut guest.memory,
        FORMAT_DEST,
        WAVE_FORMAT_PCM,
        1,
        8000,
        2,
        16,
    );
    let round_trip = open_stream(&mut guest);
    guest.memory.write_bytes(source, &oracle_encoded).unwrap();
    let round_bytes = convert(
        &mut guest,
        round_trip,
        source,
        dest,
        IMA_BLOCK as u32,
        (IMA_FRAMES_PER_BLOCK * 2) as u32,
    );
    assert_eq!(round_bytes as usize, oracle_pcm_bytes.len());
    let mut signal = 0.0f64;
    let mut noise = 0.0f64;
    for (index, sample) in oracle_source.iter().enumerate() {
        let value = guest.u16_at(dest + 2 * index as u64) as i16;
        signal += f64::from(*sample) * f64::from(*sample);
        let delta = f64::from(value - *sample);
        noise += delta * delta;
    }
    let snr = 10.0 * (signal / noise.max(1.0)).log10();
    println!("IMA ADPCM round-trip SNR: {snr:.2} dB");
    assert!(snr > 15.0, "SNR fell to {snr:.2} dB");
    assert_eq!(
        guest.call("acmStreamClose", &[round_trip, 0]),
        MMSYSERR_NOERROR
    );

    for handle in [encoder, decoder, oracle_handle, oracle_encoder] {
        assert_eq!(guest.call("acmStreamClose", &[handle, 0]), MMSYSERR_NOERROR);
    }
}

/// The driver, format and filter queries validate their documented arguments
/// and then report the one-driver table honestly: the built-in driver can be
/// prioritised as a no-op, but it cannot be removed or enumerated.
#[test]
fn driver_queries_validate_their_arguments() {
    let _serial = serial();
    let mut guest = Guest::new(IMPORTS, &[]);
    const MMSYSERR_INVALHANDLE: u64 = 5;
    const MMSYSERR_NOTSUPPORTED: u64 = 8;
    const MMSYSERR_INVALPARAM: u64 = 11;

    assert_eq!(
        guest.call("acmDriverDetails", &[0, HANDLE_OUT, 0]),
        MMSYSERR_INVALHANDLE
    );
    assert_eq!(
        guest.call("acmDriverDetails", &[1, 0, 0]),
        MMSYSERR_INVALPARAM
    );
    assert_eq!(
        guest.call("acmDriverDetails", &[1, HANDLE_OUT, 0]),
        MMSYSERR_NOTSUPPORTED
    );

    guest.memory.write_bytes(HANDLE_OUT, &[0xAA; 8]).unwrap();
    assert_eq!(
        guest.call("acmDriverAdd", &[0, 0, 0, 0]),
        MMSYSERR_INVALPARAM
    );
    assert_eq!(
        guest.call("acmDriverAdd", &[HANDLE_OUT, 0, 0, 0]),
        MMSYSERR_NOTSUPPORTED
    );
    assert_eq!(guest.u64_at(HANDLE_OUT), 0);

    assert_eq!(guest.call("acmDriverPriority", &[1, 0, 1]), 0);
    assert_eq!(
        guest.call("acmDriverPriority", &[1, 0, 8]),
        MMSYSERR_INVALPARAM
    );
    assert_eq!(
        guest.call("acmDriverPriority", &[2, 0, 1]),
        MMSYSERR_INVALHANDLE
    );
    assert_eq!(
        guest.call("acmDriverRemove", &[1, 0]),
        MMSYSERR_NOTSUPPORTED
    );

    assert_eq!(
        guest.call("acmFormatTagEnum", &[1, 0, 0, 0, 0]),
        MMSYSERR_INVALPARAM
    );
    assert_eq!(
        guest.call("acmFormatTagEnum", &[1, HANDLE_OUT, SCRATCH, 0, 0]),
        MMSYSERR_NOTSUPPORTED
    );
    assert_eq!(
        guest.call("acmFilterEnum", &[1, HANDLE_OUT, SCRATCH, 0, 0]),
        MMSYSERR_NOTSUPPORTED
    );
    assert_eq!(
        guest.call("acmFormatDetails", &[1, HANDLE_OUT, 0]),
        MMSYSERR_NOTSUPPORTED
    );
    assert_eq!(
        guest.call("acmFilterDetails", &[1, HANDLE_OUT, 0]),
        MMSYSERR_NOTSUPPORTED
    );
}
