// SPDX-License-Identifier: GPL-3.0-or-later

//! Stateful decoding of complete, single-stream Opus packets.

pub use opus_pure::Error;

/// Host input limit including framing and padding. Larger padded packets are refused.
pub const MAX_PACKET_BYTES: usize = 64 * 1024;

/// Inspect duration before reserving output. Payload validation happens at decode.
pub fn packet_frames(packet: &[u8], rate_hz: i32) -> Result<usize, Error> {
    if packet.len() > MAX_PACKET_BYTES {
        return Err(Error::InvalidArgument("Opus packet exceeds host limit"));
    }
    opus_pure::packet::samples(packet, rate_hz)
}

/// One stream's prediction history. Use a fresh decoder after a discontinuity.
pub struct OpusDecoder {
    codec: opus_pure::OpusDecoder,
    rate: i32,
}

impl OpusDecoder {
    /// Select mono or stereo output at 8, 12, 16, 24 or 48 kHz.
    pub fn new(rate_hz: i32, channels: usize) -> Result<Self, Error> {
        Ok(Self {
            codec: opus_pure::OpusDecoder::new(rate_hz, channels)?,
            rate: rate_hz,
        })
    }

    /// Decode one packet to interleaved signed 16-bit PCM, returning frames per channel.
    ///
    /// Allow up to 120 ms of output (5,760 frames at 48 kHz). The codec checks
    /// capacity before decoding. Empty packets never invoke loss concealment.
    /// Discard the stream on a codec failure; history may have changed.
    pub fn decode_s16(&mut self, packet: &[u8], output: &mut [i16]) -> Result<usize, Error> {
        let frames = packet_frames(packet, self.rate)?;
        self.codec.decode_s16(packet, frames, output)
    }

    /// Decode interleaved float PCM without integer quantization or soft clipping.
    /// As with `decode_s16`, discard the decoder after a codec failure.
    pub fn decode_f32(&mut self, packet: &[u8], output: &mut [f32]) -> Result<usize, Error> {
        let frames = packet_frames(packet, self.rate)?;
        self.codec.decode(packet, frames, output)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stereo_silence_writes_only_the_declared_duration() {
        let mut decoder = OpusDecoder::new(48_000, 2).unwrap();
        let mut pcm = [123; 1921];
        // One 20 ms full-band CELT silence frame.
        let frames = decoder.decode_s16(&[0xf8, 0xff, 0xfe], &mut pcm).unwrap();
        assert_eq!(frames, 960);
        assert_eq!(pcm[..1920], [0; 1920]);
        assert_eq!(pcm[1920], 123);
    }

    #[test]
    fn synthetic_tone_retains_its_period_across_packets() {
        let mut encoder =
            opus_pure::OpusEncoder::new(48_000, 1, opus_pure::Application::Audio).unwrap();
        let mut decoder = OpusDecoder::new(48_000, 1).unwrap();
        let tone: Vec<_> = (0..960)
            .map(|i| 0.5 * (std::f32::consts::TAU * i as f32 / 48.0).sin())
            .collect();
        let mut packet = [0; opus_pure::MAX_PACKET_BYTES];
        let mut pcm = [0; 1920];
        for block in pcm.chunks_exact_mut(960) {
            let bytes = encoder.encode(&tone, 960, &mut packet).unwrap();
            assert_eq!(decoder.decode_s16(&packet[..bytes], block).unwrap(), 960);
        }
        // After encoder delay, a 1 kHz wave reverses sign every 24 samples.
        let correlation = |lag: usize| {
            (720..1800)
                .map(|i| i64::from(pcm[i]) * i64::from(pcm[i + lag]))
                .sum::<i64>()
        };
        let energy = correlation(0);
        assert!(energy > 0);
        assert!(correlation(24) < -energy / 2);
        assert!(correlation(48) > energy / 2);
    }

    #[test]
    fn invalid_configuration_framing_and_capacity_are_rejected() {
        assert!(OpusDecoder::new(44_100, 2).is_err());
        assert!(OpusDecoder::new(48_000, 3).is_err());
        let mut decoder = OpusDecoder::new(48_000, 2).unwrap();
        // Provide room for both frames so malformed VBR lengths reach the parser.
        let mut pcm = [123; 3840];
        for packet in [&[][..], &[0xfb], &[0xfb, 7], &[0xfa, 100]] {
            assert!(matches!(
                decoder.decode_s16(packet, &mut pcm),
                Err(Error::InvalidPacket(_))
            ));
        }
        assert!(matches!(
            decoder.decode_s16(&vec![0; MAX_PACKET_BYTES + 1], &mut pcm),
            Err(Error::InvalidArgument(_))
        ));
        assert!(matches!(
            decoder.decode_s16(&[0xf8, 0xff, 0xfe], &mut pcm[..1919]),
            Err(Error::BufferTooSmall { .. })
        ));
        assert_eq!(pcm, [123; 3840]);
    }
}
