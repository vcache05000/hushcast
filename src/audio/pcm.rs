use super::AudioEncoder;
use anyhow::Result;

/// Uncompressed 16-bit little-endian stereo PCM encoder (codec_id = 0x01).
pub struct Pcm16Encoder;

impl AudioEncoder for Pcm16Encoder {
    fn codec_id(&self) -> u8 {
        0x01
    }

    fn encode_into(&mut self, stereo_f32: &[f32], out: &mut Vec<u8>) -> Result<()> {
        out.clear();
        out.reserve(stereo_f32.len() * 2);
        for &sample in stereo_f32 {
            let clamped = sample.clamp(-1.0, 1.0);
            let s16 = (clamped * 32767.0).round() as i16;
            out.extend_from_slice(&s16.to_le_bytes());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pcm16_clamps_and_encodes_le() {
        let mut enc = Pcm16Encoder;
        let bytes = enc.encode(&[0.0, 1.0, -1.0, 1.5, -1.5]).unwrap();
        assert_eq!(bytes.len(), 10);
        assert_eq!(i16::from_le_bytes([bytes[0], bytes[1]]), 0);
        assert_eq!(i16::from_le_bytes([bytes[2], bytes[3]]), 32767);
        assert_eq!(i16::from_le_bytes([bytes[4], bytes[5]]), -32767);
        assert_eq!(i16::from_le_bytes([bytes[6], bytes[7]]), 32767);
        assert_eq!(i16::from_le_bytes([bytes[8], bytes[9]]), -32767);

        // Reusing a caller buffer matches the allocating wrapper.
        let mut reused = Vec::new();
        enc.encode_into(&[0.0, 1.0, -1.0, 1.5, -1.5], &mut reused)
            .unwrap();
        assert_eq!(reused, bytes);
    }
}
