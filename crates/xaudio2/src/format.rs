// SPDX-License-Identifier: GPL-3.0-or-later

//! Wave format validation and bounded decoding of a single audio block.

use crate::consts::{XAUDIO2_MAX_AUDIO_CHANNELS, XAUDIO2_MAX_SAMPLE_RATE, XAUDIO2_MIN_SAMPLE_RATE};
use crate::hresult::Error;

const PCM_TAG: u16 = 1;
const ADPCM_TAG: u16 = 2;
const FLOAT_TAG: u16 = 3;
const XMA_TAG: u16 = 0x165;
const XMA2_TAG: u16 = 0x166;
const EXTENSIBLE_TAG: u16 = 0xfffe;
// Canonical audio subtype GUID base, following the little-endian Data1 tag.
const SUBTYPE_GUID_TAIL: [u8; 12] = [0, 0, 0x10, 0, 0x80, 0, 0, 0xaa, 0, 0x38, 0x9b, 0x71];

// Microsoft Multimedia Data Standards Update, April 15, 1994, pp. 22–25.
const COEFFICIENTS: [(i16, i16); 7] = [
    (256, 0),
    (512, -256),
    (0, 0),
    (192, 64),
    (240, 0),
    (460, -208),
    (392, -232),
];
const ADAPTATION: [i128; 16] = [
    230, 230, 230, 230, 307, 409, 512, 614, 768, 614, 512, 409, 307, 230, 230, 230,
];

/// The sample encoding of a wave format.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SampleFormat {
    /// Linear PCM with 8 bits per sample (unsigned, centre 128).
    Pcm8,
    /// Linear PCM with 16 bits per sample.
    Pcm16,
    /// Packed signed linear PCM with 24 bits per sample.
    Pcm24,
    /// Linear PCM with 32 bits per sample.
    Pcm32,
    /// IEEE float with 32 bits per sample.
    Float32,
    /// Microsoft ADPCM, using the seven standard predictor coefficients.
    MsAdpcm {
        /// Decoded frames in each compressed block.
        samples_per_block: u16,
    },
}

/// The wave format of a source voice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WaveFormat {
    /// The sample encoding.
    pub format: SampleFormat,
    /// The number of channels.
    pub channels: u16,
    /// The sample rate in hertz.
    pub sample_rate: u32,
    /// The size of one encoded block in bytes (one frame for PCM/float).
    pub block_align: u16,
}

impl WaveFormat {
    /// The number of bytes a WAVEFORMATEX structure occupies on the wire.
    pub const STRUCTURE_SIZE: usize = 18;

    /// Maximum supported header read, including the bounded XMA2 header.
    pub const MAX_STRUCTURE_SIZE: usize = 52;

    /// Minimum readable header for the given format tag. PCM can use the
    /// 16-byte PCMWAVEFORMAT structure, which has no `cbSize` field.
    pub const fn header_size(format_tag: u16) -> usize {
        match format_tag {
            PCM_TAG => 16,
            _ => Self::STRUCTURE_SIZE,
        }
    }

    /// Determine the full header size from a base header, refusing malformed
    /// extension sizes before the caller reads any extension from guest memory.
    /// Unsupported tags other than XMA2 require only the base header.
    pub fn required_size(header: &[u8]) -> Result<usize, Error> {
        let Some(tag) = header.first_chunk::<2>() else {
            return Err(Error::InvalidArg("a wave format needs a format tag"));
        };
        let tag = u16::from_le_bytes(*tag);
        let base = Self::header_size(tag);
        if header.len() < base {
            return Err(Error::InvalidArg("the wave format header is incomplete"));
        }
        let extra = match tag {
            ADPCM_TAG => 32,
            XMA2_TAG => 34,
            EXTENSIBLE_TAG => 22,
            FLOAT_TAG => 0,
            _ => return Ok(base),
        };
        if usize::from(read_u16(header, 16)) != extra {
            return Err(Error::InvalidArg(
                "the wave format extension size is invalid",
            ));
        }
        Ok(base + extra)
    }

    /// Reads a PCMWAVEFORMAT or WAVEFORMATEX header, including any supported
    /// format extension. Malformed headers are invalid arguments, while
    /// well-formed unsupported encodings are explicitly refused.
    pub fn parse(bytes: &[u8]) -> Result<Self, Error> {
        let required = Self::required_size(bytes)?;
        if bytes.len() < required {
            return Err(Error::InvalidArg("the wave format extension is incomplete"));
        }
        let mut tag = read_u16(bytes, 0);
        if tag == XMA_TAG {
            return Err(Error::NotImplemented("XMA1 decoding is not implemented"));
        }
        if !matches!(
            tag,
            PCM_TAG | FLOAT_TAG | ADPCM_TAG | XMA2_TAG | EXTENSIBLE_TAG
        ) {
            return Err(Error::NotImplemented("the wave format tag is not modelled"));
        }
        let channels = read_u16(bytes, 2);
        let sample_rate = read_u32(bytes, 4);
        let average_bytes = read_u32(bytes, 8);
        let block_align = read_u16(bytes, 12);
        let bits = read_u16(bytes, 14);
        validate_common(channels, sample_rate)?;

        if tag == XMA2_TAG {
            return reject_xma2(bytes);
        }
        if tag == EXTENSIBLE_TAG {
            tag = extensible_subtype(bytes, bits)?;
        }

        // The guest's block align and average byte rate are not trusted
        // as the frame stride: a linear format's stride is derived from
        // its channel count and bit depth, and the reference
        // implementations derive it the same way instead of refusing a
        // header whose redundant fields disagree. ADPCM keeps its
        // guest block align, which validate checks against the block
        // layout the decoder reads.
        let mut normalized_align = block_align;
        let format = if tag == ADPCM_TAG {
            if bits != 4 {
                return Err(Error::InvalidArg(
                    "Microsoft ADPCM must use four bits per sample",
                ));
            }
            if usize::from(read_u16(bytes, 20)) != COEFFICIENTS.len() {
                return Err(Error::InvalidArg(
                    "Microsoft ADPCM needs seven coefficient pairs",
                ));
            }
            for (index, &(first, second)) in COEFFICIENTS.iter().enumerate() {
                if (
                    read_i16(bytes, 22 + index * 4),
                    read_i16(bytes, 24 + index * 4),
                ) != (first, second)
                {
                    return Err(Error::InvalidArg(
                        "the Microsoft ADPCM coefficients are invalid",
                    ));
                }
            }
            SampleFormat::MsAdpcm {
                samples_per_block: read_u16(bytes, 18),
            }
        } else {
            if tag == PCM_TAG && (bits == 0 || !bits.is_multiple_of(8)) {
                return Err(Error::InvalidArg(
                    "a PCM bit depth must be a nonzero multiple of 8",
                ));
            }
            if tag == FLOAT_TAG && bits != 32 {
                return Err(Error::InvalidArg(
                    "an IEEE float wave format must be 32 bits",
                ));
            }
            let expected_align = u32::from(channels) * u32::from(bits) / 8;
            // Channels are bounded by validate_common above (at most
            // 64) and bits by the tag checks, so the derived stride
            // always fits the u16 the model stores. The guest's own
            // block align and average byte rate are ignored, as they
            // are by the reference implementations.
            let _ = average_bytes;
            normalized_align = u16::try_from(expected_align)
                .map_err(|_| Error::InvalidArg("the block alignment does not match the format"))?;
            match (tag, bits) {
                (PCM_TAG, 8) => SampleFormat::Pcm8,
                (PCM_TAG, 16) => SampleFormat::Pcm16,
                (PCM_TAG, 24) => SampleFormat::Pcm24,
                (PCM_TAG, 32) => SampleFormat::Pcm32,
                (FLOAT_TAG, 32) => SampleFormat::Float32,
                _ => return Err(Error::NotImplemented("the PCM bit depth is not modelled")),
            }
        };
        let wave = Self {
            format,
            channels,
            sample_rate,
            block_align: normalized_align,
        };
        wave.validate()?;
        if matches!(format, SampleFormat::MsAdpcm { .. }) {
            let expected = sample_rate * u32::from(block_align) / wave.frames_per_block();
            if average_bytes != expected {
                return Err(Error::InvalidArg(
                    "the ADPCM average byte rate does not match the format",
                ));
            }
        }
        Ok(wave)
    }

    /// Verify the encoding, channel count, block size and sample rate, including
    /// directly constructed and reconfigured formats.
    pub fn validate(&self) -> Result<(), Error> {
        validate_common(self.channels, self.sample_rate)?;
        let channels = u32::from(self.channels);
        let expected = match self.format {
            SampleFormat::Pcm8 => channels,
            SampleFormat::Pcm16 => channels * 2,
            SampleFormat::Pcm24 => channels * 3,
            SampleFormat::Pcm32 | SampleFormat::Float32 => channels * 4,
            SampleFormat::MsAdpcm { samples_per_block } => {
                if !(32..=512).contains(&samples_per_block) {
                    return Err(Error::InvalidArg(
                        "ADPCM block frame count must be between 32 and 512",
                    ));
                }
                // There are seven header bytes per channel and four bits per
                // channel for each remaining frame. The bounded subset requires
                // no trailing padding nibbles.
                let nibbles = channels * u32::from(samples_per_block - 2);
                if !nibbles.is_multiple_of(2) {
                    return Err(Error::InvalidArg(
                        "ADPCM blocks must contain whole encoded bytes",
                    ));
                }
                7 * channels + nibbles / 2
            }
        };
        if u32::from(self.block_align) != expected {
            return Err(Error::InvalidArg(
                "the block alignment does not match the format",
            ));
        }
        // Any channel count inside the documented maximum is modelled
        // for the linear encodings. Microsoft ADPCM stays mono/stereo:
        // its block header carries at most two channels of predictor
        // state, and the decoder's per-channel state is bounded to two.
        if matches!(self.format, SampleFormat::MsAdpcm { .. }) && !matches!(self.channels, 1 | 2) {
            return Err(Error::NotImplemented(
                "the channel count is not modelled for this encoding",
            ));
        }
        Ok(())
    }

    /// Decoded frames represented by one encoded block.
    pub const fn frames_per_block(&self) -> u32 {
        match self.format {
            SampleFormat::MsAdpcm { samples_per_block } => samples_per_block as u32,
            _ => 1,
        }
    }

    /// Count decoded frames, including the silence-padded terminal ADPCM block.
    /// Linear encodings must contain complete frames.
    pub fn frame_count(&self, audio_bytes: u32) -> Result<u32, Error> {
        self.validate()?;
        let align = u32::from(self.block_align);
        let tail = audio_bytes % align;
        if tail != 0
            && (!matches!(self.format, SampleFormat::MsAdpcm { .. })
                || tail < 7 * u32::from(self.channels))
        {
            return Err(Error::InvalidArg("the final audio block is incomplete"));
        }
        audio_bytes
            .div_ceil(align)
            .checked_mul(self.frames_per_block())
            .ok_or(Error::InvalidArg("the decoded frame count overflows"))
    }

    /// Decode one encoded block to interleaved f32 samples. A short terminal
    /// ADPCM block with a complete header is padded with decoded silence.
    /// Integer samples use a power-of-two full-scale divisor. Float samples
    /// must be finite. Only the input block is read, with no external state.
    pub fn decode_block(&self, bytes: &[u8]) -> Result<Vec<f32>, Error> {
        self.validate()?;
        let max_size = usize::from(self.block_align);
        let min_size = match self.format {
            SampleFormat::MsAdpcm { .. } => 7 * usize::from(self.channels),
            _ => max_size,
        };
        if !(min_size..=max_size).contains(&bytes.len()) {
            return Err(Error::InvalidArg(
                "the encoded audio block has the wrong size",
            ));
        }
        match self.format {
            SampleFormat::MsAdpcm { samples_per_block } => decode_adpcm(
                bytes,
                usize::from(self.channels),
                usize::from(samples_per_block),
            ),
            _ => self.decode_linear(bytes),
        }
    }

    /// Decode a bounded contiguous span of uncompressed frames without allocating per frame.
    pub(crate) fn decode_linear(&self, bytes: &[u8]) -> Result<Vec<f32>, Error> {
        let mut samples = Vec::new();
        self.decode_linear_into(bytes, &mut samples)?;
        Ok(samples)
    }

    /// Decode a linear span into an existing buffer, keeping its allocation.
    /// The samples are exactly the ones [`Self::decode_linear`] produces.
    pub(crate) fn decode_linear_into(
        &self,
        bytes: &[u8],
        samples: &mut Vec<f32>,
    ) -> Result<(), Error> {
        self.validate()?;
        if !bytes.len().is_multiple_of(usize::from(self.block_align)) {
            return Err(Error::InvalidArg(
                "the linear audio span has an incomplete frame",
            ));
        }
        samples.clear();
        match self.format {
            SampleFormat::Pcm8 => {
                samples.extend(bytes.iter().map(|&byte| (f32::from(byte) - 128.0) / 128.0))
            }
            SampleFormat::Pcm16 => samples.extend(
                bytes
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|b| f32::from(i16::from_le_bytes(*b)) / 32_768.0),
            ),
            SampleFormat::Pcm24 => samples.extend(bytes.as_chunks::<3>().0.iter().map(|b| {
                let signed = i32::from_le_bytes([0, b[0], b[1], b[2]]) >> 8;
                signed as f32 / 8_388_608.0
            })),
            SampleFormat::Float32 => {
                for b in bytes.as_chunks::<4>().0 {
                    let sample = f32::from_le_bytes(*b);
                    if !sample.is_finite() {
                        return Err(Error::InvalidArg("the float sample is not finite"));
                    }
                    samples.push(sample);
                }
            }
            SampleFormat::Pcm32 => samples.extend(
                bytes
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .map(|b| i32::from_le_bytes(*b) as f32 / 2_147_483_648.0),
            ),
            SampleFormat::MsAdpcm { .. } => {
                return Err(Error::InvalidArg(
                    "linear audio decoding requires PCM or IEEE float",
                ));
            }
        }
        Ok(())
    }
}

/// The validated metadata of an XMA2 wave format header.
///
/// XMA2 decoding is not implemented. Keeping the parsed fields here means a
/// future stateful decoder receives them instead of losing them with the
/// decoder refusal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Xma2Info {
    /// The number of XMA streams the channels are grouped into.
    pub streams: u16,
    /// Decoded samples in one encoded block.
    pub samples_per_block: u32,
    /// Encoded bytes in one block, always a multiple of 2048.
    pub block_bytes: u32,
}

impl Xma2Info {
    /// Validate and read the 34-byte XMA2 extension of a WAVEFORMATEX header.
    ///
    /// A header that is not XMA2, is truncated, or carries an invalid or
    /// unbounded extent is an invalid argument, exactly as
    /// [`WaveFormat::parse`] reports it. A valid header yields its metadata
    /// even though decoding itself remains unimplemented.
    pub fn parse(bytes: &[u8]) -> Result<Self, Error> {
        if bytes.first_chunk::<2>().map(|tag| u16::from_le_bytes(*tag)) != Some(XMA2_TAG) {
            return Err(Error::InvalidArg("the wave format is not XMA2"));
        }
        let required = WaveFormat::required_size(bytes)?;
        if bytes.len() < required {
            return Err(Error::InvalidArg("the wave format extension is incomplete"));
        }
        let channels = read_u16(bytes, 2);
        let sample_rate = read_u32(bytes, 4);
        let align = read_u16(bytes, 12);
        let bits = read_u16(bytes, 14);
        validate_common(channels, sample_rate)?;
        let streams = read_u16(bytes, 18);
        let mask = read_u32(bytes, 20);
        let samples = read_u32(bytes, 24);
        let block_bytes = read_u32(bytes, 28);
        let play_begin = read_u32(bytes, 32);
        let play_length = read_u32(bytes, 36);
        let loop_begin = read_u32(bytes, 40);
        let loop_length = read_u32(bytes, 44);
        let loop_count = bytes[48];
        let block_count = read_u16(bytes, 50);
        if streams == 0
            || streams > channels
            || streams.saturating_mul(2) < channels
            || (mask != 0 && mask.count_ones() != u32::from(channels))
            || bits != 16
            || u32::from(align) != u32::from(channels) * 2
            || samples == 0
            || block_bytes == 0
            || !block_bytes.is_multiple_of(2048)
            || block_count == 0
            || u64::from(block_bytes) * u64::from(block_count) > u64::from(u32::MAX)
            || play_begin
                .checked_add(play_length)
                .is_none_or(|end| end > samples)
            || loop_begin
                .checked_add(loop_length)
                .is_none_or(|end| end > samples)
            || (loop_count != 0 && loop_length == 0)
        {
            return Err(Error::InvalidArg(
                "the XMA2 header has an invalid or unbounded extent",
            ));
        }
        Ok(Self {
            streams,
            samples_per_block: samples,
            block_bytes,
        })
    }
}

fn extensible_subtype(bytes: &[u8], container_bits: u16) -> Result<u16, Error> {
    if bytes[28..40] != SUBTYPE_GUID_TAIL {
        return Err(Error::NotImplemented(
            "the extensible format subtype is not modelled",
        ));
    }
    let tag = match read_u32(bytes, 24) {
        1 => PCM_TAG,
        3 => FLOAT_TAG,
        _ => {
            return Err(Error::NotImplemented(
                "the extensible format subtype is not modelled",
            ));
        }
    };
    // The container width is the sample width the decoder reads, and
    // it stays bounded to a nonzero multiple of eight bits. The valid
    // bit count and the speaker mask are ignored, as they are by the
    // reference implementations: a guest extensible header whose valid
    // bits differ from its container width, or whose mask names a
    // layout outside the canonical set, is decoded at its container
    // width instead of refused. Channel and rate bounds were already
    // applied by validate_common before this call.
    if container_bits == 0 || !container_bits.is_multiple_of(8) {
        return Err(Error::InvalidArg("invalid extensible container bit count"));
    }
    Ok(tag)
}

fn validate_common(channels: u16, sample_rate: u32) -> Result<(), Error> {
    if channels == 0 || u32::from(channels) > XAUDIO2_MAX_AUDIO_CHANNELS {
        return Err(Error::InvalidArg("the channel count is out of range"));
    }
    if !(XAUDIO2_MIN_SAMPLE_RATE..=XAUDIO2_MAX_SAMPLE_RATE).contains(&sample_rate) {
        return Err(Error::InvalidArg("the sample rate is out of range"));
    }
    Ok(())
}

/// Validate bounded XMA2 metadata without decoding or allocating audio.
///
/// The metadata stays available through [`Xma2Info::parse`]; this refusal
/// reports only that the decoder itself is not implemented.
fn reject_xma2(bytes: &[u8]) -> Result<WaveFormat, Error> {
    let _info = Xma2Info::parse(bytes)?;
    Err(Error::NotImplemented("XMA2 decoding is not implemented"))
}

#[derive(Clone, Copy, Default)]
struct AdpcmChannel {
    coefficients: (i16, i16),
    delta: i128,
    recent: i128,
    older: i128,
}

impl AdpcmChannel {
    fn decode(&mut self, nibble: u8) -> f32 {
        let (first, second) = self.coefficients;
        let prediction = (self.recent * i128::from(first) + self.older * i128::from(second)) / 256;
        let error = i128::from((nibble as i8) << 4 >> 4);
        let sample = (prediction + self.delta * error).clamp(-32_768, 32_767);

        // A step beyond this bound cannot affect a decoded sample. Even if all
        // 510 remaining nibbles shrink it by the smallest factor (230/256),
        // it stays above the largest absolute prediction plus the PCM range.
        // Split the fixed-point multiplication to keep intermediate products
        // within i128 even when a malicious block repeatedly triples the step.
        const MAX_STEP: i128 = 1 << 120;
        let ratio = ADAPTATION[usize::from(nibble)];
        self.delta =
            (self.delta / 256 * ratio + self.delta % 256 * ratio / 256).clamp(16, MAX_STEP);
        self.older = self.recent;
        self.recent = sample;
        sample as f32 / 32_768.0
    }
}

fn decode_adpcm(bytes: &[u8], channels: usize, frames: usize) -> Result<Vec<f32>, Error> {
    let mut state = [AdpcmChannel::default(); 2];
    let mut output = Vec::with_capacity(frames * channels);
    for (channel, state) in state[..channels].iter_mut().enumerate() {
        state.coefficients = *COEFFICIENTS
            .get(usize::from(bytes[channel]))
            .ok_or(Error::InvalidArg("the ADPCM predictor index is invalid"))?;
        state.delta = i128::from(read_u16(bytes, channels + channel * 2));
        if state.delta < 16 {
            return Err(Error::InvalidArg(
                "the ADPCM initial quantization step is too small",
            ));
        }
        state.recent = i128::from(read_i16(bytes, 3 * channels + channel * 2));
        state.older = i128::from(read_i16(bytes, 5 * channels + channel * 2));
        output.push(state.older as f32 / 32_768.0);
    }
    output.extend(
        state[..channels]
            .iter()
            .map(|state| state.recent as f32 / 32_768.0),
    );
    for (index, nibble) in bytes[7 * channels..]
        .iter()
        .flat_map(|byte| [byte >> 4, byte & 0xf])
        .enumerate()
    {
        output.push(state[index % channels].decode(nibble));
    }
    output.resize(frames * channels, 0.0);
    Ok(output)
}

fn read_u16(bytes: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([bytes[at], bytes[at + 1]])
}

fn read_i16(bytes: &[u8], at: usize) -> i16 {
    i16::from_le_bytes([bytes[at], bytes[at + 1]])
}

fn read_u32(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pcm_header(channels: u16, rate: u32, bits: u16) -> [u8; 18] {
        let mut bytes = [0u8; 18];
        let align = u32::from(channels) * u32::from(bits) / 8;
        bytes[0..2].copy_from_slice(&1u16.to_le_bytes());
        bytes[2..4].copy_from_slice(&channels.to_le_bytes());
        bytes[4..8].copy_from_slice(&rate.to_le_bytes());
        bytes[8..12].copy_from_slice(&(rate * align).to_le_bytes());
        bytes[12..14].copy_from_slice(&(align as u16).to_le_bytes());
        bytes[14..16].copy_from_slice(&bits.to_le_bytes());
        bytes
    }

    #[test]
    fn pcm8_and_pcm32_headers_and_samples_decode() {
        // 8-bit PCM is unsigned with centre 128: 0 -> -1, 128 -> 0,
        // 255 -> 127/128, 64 -> -0.5.
        let format = WaveFormat::parse(&pcm_header(2, 44_100, 8)).unwrap();
        assert_eq!(format.format, SampleFormat::Pcm8);
        assert_eq!(format.block_align, 2);
        assert_eq!(
            format.decode_linear(&[0, 128, 255, 64]).unwrap(),
            [-1.0, 0.0, 127.0 / 128.0, -0.5]
        );
        // 32-bit PCM is signed over the full i32 range.
        let format = WaveFormat::parse(&pcm_header(1, 48_000, 32)).unwrap();
        assert_eq!(format.format, SampleFormat::Pcm32);
        assert_eq!(format.block_align, 4);
        let mut bytes = Vec::new();
        for sample in [i32::MIN, 0, 0x4000_0000, -0x4000_0000] {
            bytes.extend_from_slice(&sample.to_le_bytes());
        }
        assert_eq!(
            format.decode_linear(&bytes).unwrap(),
            [-1.0, 0.0, 0.5, -0.5]
        );
    }

    fn xma2_header(
        streams: u16,
        mask: u32,
        samples: u32,
        block_bytes: u32,
        block_count: u16,
    ) -> Vec<u8> {
        // Two 16-bit channels give a four-byte block alignment.
        let mut header = pcm_header(2, 48_000, 16).to_vec();
        header[0..2].copy_from_slice(&XMA2_TAG.to_le_bytes());
        header[16..18].copy_from_slice(&34u16.to_le_bytes());
        header.extend_from_slice(&streams.to_le_bytes());
        header.extend_from_slice(&mask.to_le_bytes());
        header.extend_from_slice(&samples.to_le_bytes());
        header.extend_from_slice(&block_bytes.to_le_bytes());
        header.extend_from_slice(&0u32.to_le_bytes()); // play begin
        header.extend_from_slice(&samples.to_le_bytes()); // play length
        header.extend_from_slice(&0u32.to_le_bytes()); // loop begin
        header.extend_from_slice(&0u32.to_le_bytes()); // loop length
        header.push(0); // loop count
        header.push(4); // encoder version
        header.extend_from_slice(&block_count.to_le_bytes());
        header
    }

    #[test]
    fn xma2_metadata_is_parsed_and_decoding_stays_refused() {
        for (streams, mask, samples, block_bytes, block_count) in [
            (1u16, 3u32, 512u32, 2048u32, 1u16),
            (2, 0, 1024, 4096, 4),
            (1, 3, 4096, 8192, 2),
        ] {
            let header = xma2_header(streams, mask, samples, block_bytes, block_count);
            assert_eq!(
                Xma2Info::parse(&header).unwrap(),
                Xma2Info {
                    streams,
                    samples_per_block: samples,
                    block_bytes,
                }
            );
            assert!(matches!(
                WaveFormat::parse(&header),
                Err(Error::NotImplemented("XMA2 decoding is not implemented"))
            ));
        }
    }

    #[test]
    fn xma2_parse_rejects_a_non_xma2_header() {
        for tag in [PCM_TAG, XMA_TAG, 0x1234] {
            let mut header = xma2_header(1, 3, 512, 2048, 1);
            header[0..2].copy_from_slice(&tag.to_le_bytes());
            assert_eq!(
                Xma2Info::parse(&header),
                Err(Error::InvalidArg("the wave format is not XMA2")),
                "tag {tag:#06x}"
            );
        }
        assert!(matches!(
            Xma2Info::parse(&[]),
            Err(Error::InvalidArg("the wave format is not XMA2"))
        ));
    }

    #[test]
    fn xma2_parse_rejects_invalid_metadata() {
        let base = xma2_header(1, 3, 512, 2048, 1);
        let cases: [(&str, usize, Vec<u8>); 13] = [
            ("zero streams", 18, 0u16.to_le_bytes().to_vec()),
            ("too many streams", 18, 3u16.to_le_bytes().to_vec()),
            ("mask mismatch", 20, 1u32.to_le_bytes().to_vec()),
            ("wrong bit depth", 14, 8u16.to_le_bytes().to_vec()),
            ("wrong block align", 12, 2u16.to_le_bytes().to_vec()),
            ("zero samples", 24, 0u32.to_le_bytes().to_vec()),
            ("zero block bytes", 28, 0u32.to_le_bytes().to_vec()),
            ("unaligned block bytes", 28, 2049u32.to_le_bytes().to_vec()),
            ("zero block count", 50, 0u16.to_le_bytes().to_vec()),
            (
                "play range past samples",
                32,
                u32::MAX.to_le_bytes().to_vec(),
            ),
            (
                "loop range past samples",
                40,
                u32::MAX.to_le_bytes().to_vec(),
            ),
            ("loop count without loop", 48, vec![1]),
            ("wrong channel count", 2, 0u16.to_le_bytes().to_vec()),
        ];
        for (name, at, patch) in cases {
            let mut header = base.clone();
            header[at..at + patch.len()].copy_from_slice(&patch);
            assert!(
                matches!(Xma2Info::parse(&header), Err(Error::InvalidArg(_))),
                "{name}: {:?}",
                Xma2Info::parse(&header)
            );
        }
        // The encoded extent must fit in a 32-bit byte count.
        let mut oversized = base.clone();
        oversized[28..32].copy_from_slice(&0xffff_f800u32.to_le_bytes());
        oversized[50..52].copy_from_slice(&2u16.to_le_bytes());
        assert!(matches!(
            Xma2Info::parse(&oversized),
            Err(Error::InvalidArg(_))
        ));
        // The extension size and length are structural.
        let mut wrong_size = base.clone();
        wrong_size[16..18].copy_from_slice(&33u16.to_le_bytes());
        assert!(matches!(
            Xma2Info::parse(&wrong_size),
            Err(Error::InvalidArg(_))
        ));
        assert!(matches!(
            Xma2Info::parse(&base[..51]),
            Err(Error::InvalidArg(_))
        ));
    }
}
