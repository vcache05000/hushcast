use super::{AudioEncoder, TARGET_SAMPLE_RATE};
use anyhow::{anyhow, Result};
use opus::{Application, Bitrate, Channels, Encoder};

/// Upper bound for a single Opus packet (matches the old per-frame allocation size).
const MAX_OPUS_PACKET: usize = 4000;

/// Fixed-configuration Opus encoder: 48 kHz stereo, 20 ms frames, 128 kbps.
pub struct OpusAudioEncoder {
    encoder: Encoder,
    /// Reused output buffer so the 20 ms hot path doesn't allocate per frame.
    scratch: Vec<u8>,
}

impl OpusAudioEncoder {
    pub fn new() -> Result<Self> {
        let mut encoder = Encoder::new(
            TARGET_SAMPLE_RATE,
            Channels::Stereo,
            Application::LowDelay,
        )
        .map_err(|e| anyhow!("failed to create Opus encoder: {e}"))?;
        encoder
            .set_bitrate(Bitrate::Bits(128_000))
            .map_err(|e| anyhow!("failed to set Opus bitrate: {e}"))?;
        Ok(Self {
            encoder,
            scratch: vec![0u8; MAX_OPUS_PACKET],
        })
    }
}

impl AudioEncoder for OpusAudioEncoder {
    fn codec_id(&self) -> u8 {
        0x02
    }

    fn encode_into(&mut self, stereo_f32: &[f32], out: &mut Vec<u8>) -> Result<()> {
        let len = self
            .encoder
            .encode_float(stereo_f32, &mut self.scratch)
            .map_err(|e| anyhow!("Opus encode_float failed: {e}"))?;
        out.clear();
        out.extend_from_slice(&self.scratch[..len]);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opus_encodes_20ms_48khz_stereo_128k() {
        let mut enc = OpusAudioEncoder::new().unwrap();
        let frame = vec![0.05f32; 960 * 2];
        let pkt = enc.encode(&frame).unwrap();
        assert!(!pkt.is_empty());
        assert!(pkt.len() < 3840);

        // Silence also encodes to a tiny packet
        let silence = vec![0.0f32; 960 * 2];
        let spkt = enc.encode(&silence).unwrap();
        assert!(!spkt.is_empty());

        // Reusing a caller buffer produces the same bytes as a fresh encoder.
        let mut enc2 = OpusAudioEncoder::new().unwrap();
        let mut reused = Vec::new();
        enc2.encode_into(&frame, &mut reused).unwrap();
        assert_eq!(reused, pkt);
    }
}
