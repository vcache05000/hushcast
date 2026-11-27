pub mod jitter;
pub mod opus;
pub mod pacer;
pub mod pcm;
pub mod resampler;

use anyhow::Result;

/// Target stream sample rate required by Web Audio / Opus.
pub const TARGET_SAMPLE_RATE: u32 = 48_000;
/// Target channel count (stereo).
pub const TARGET_CHANNELS: u16 = 2;

/// Trait for encoding fixed-size 48 kHz stereo f32 frames into wire payloads.
pub trait AudioEncoder: Send {
    /// Codec identifier sent in the wire frame header (`0x01` = PCM16, `0x02` = Opus).
    fn codec_id(&self) -> u8;
    /// Encode interleaved 48 kHz stereo f32 samples (length = frame_samples * 2).
    fn encode(&mut self, stereo_f32: &[f32]) -> Result<Vec<u8>>;
}
