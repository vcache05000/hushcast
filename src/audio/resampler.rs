use super::{TARGET_CHANNELS, TARGET_SAMPLE_RATE};
use crate::capture::BufferPool;
use anyhow::Result;
use rubato::{
    Resampler, SincFixedIn, SincInterpolationParameters, SincInterpolationType, WindowFunction,
};

/// Compact the output buffer once this many consumed samples accumulate.
const COMPACT_AFTER_SAMPLES: usize = 8192;

/// Resamples arbitrary-rate/channel interleaved f32 audio into fixed-size 48 kHz stereo frames.
pub struct AudioResampler {
    in_rate: u32,
    in_channels: usize,
    frame_samples_out: usize,
    resampler: Option<SincFixedIn<f32>>,
    in_chunk_frames: usize,
    /// Per-channel deinterleaved input waiting for a full resampler chunk.
    pending_in: Vec<Vec<f32>>,
    /// Interleaved 48 kHz output not yet emitted as frames.
    pending_out: Vec<f32>,
    /// Consumed prefix of `pending_out` (avoids a memmove per frame).
    out_start: usize,
    /// Reused per-channel buffers for `process_into_buffer`.
    chunk_out: Vec<Vec<f32>>,
}

impl AudioResampler {
    /// Create a new resampler targeting 48 kHz stereo with `frame_ms` (10 or 20 ms) output frames.
    pub fn new(in_rate: u32, in_channels: u16, frame_ms: u16) -> Result<Self> {
        let in_channels = in_channels.max(1) as usize;
        let frame_samples_out = (TARGET_SAMPLE_RATE as usize * frame_ms as usize) / 1000;
        let pending_out = Vec::with_capacity(frame_samples_out * 4);

        if in_rate == TARGET_SAMPLE_RATE {
            return Ok(Self {
                in_rate,
                in_channels,
                frame_samples_out,
                resampler: None,
                in_chunk_frames: frame_samples_out,
                pending_in: vec![Vec::new(); TARGET_CHANNELS as usize],
                pending_out,
                out_start: 0,
                chunk_out: Vec::new(),
            });
        }

        let in_chunk_frames = ((in_rate as usize * frame_ms as usize) / 1000).max(64);
        let params = SincInterpolationParameters {
            sinc_len: 128,
            f_cutoff: 0.95,
            interpolation: SincInterpolationType::Linear,
            oversampling_factor: 128,
            window: WindowFunction::BlackmanHarris2,
        };
        let ratio = TARGET_SAMPLE_RATE as f64 / in_rate as f64;
        let resampler = SincFixedIn::<f32>::new(
            ratio,
            1.1,
            params,
            in_chunk_frames,
            TARGET_CHANNELS as usize,
        )?;
        let out_max = resampler.output_frames_max();

        Ok(Self {
            in_rate,
            in_channels,
            frame_samples_out,
            resampler: Some(resampler),
            in_chunk_frames,
            pending_in: vec![Vec::with_capacity(in_chunk_frames * 2); TARGET_CHANNELS as usize],
            pending_out,
            out_start: 0,
            chunk_out: vec![vec![0.0; out_max]; TARGET_CHANNELS as usize],
        })
    }

    /// Push interleaved input samples and return any complete 48 kHz stereo output frames.
    pub fn push(&mut self, interleaved: &[f32], pool: &BufferPool) -> Result<Vec<Vec<f32>>> {
        let frames = interleaved.len() / self.in_channels;

        if self.resampler.is_none() {
            self.push_native(interleaved, frames);
        } else {
            self.push_resampled(interleaved, frames)?;
        }

        Ok(self.take_ready_frames(pool))
    }

    /// 48 kHz input: interleave straight into the output buffer.
    fn push_native(&mut self, interleaved: &[f32], frames: usize) {
        self.pending_out.reserve(frames * 2);
        if self.in_channels == 1 {
            for &sample in &interleaved[..frames] {
                self.pending_out.push(sample);
                self.pending_out.push(sample);
            }
        } else {
            for f in 0..frames {
                let base = f * self.in_channels;
                self.pending_out.push(interleaved[base]);
                self.pending_out.push(interleaved[base + 1]);
            }
        }
    }

    /// Other rates: deinterleave, run rubato into reused buffers, then interleave.
    fn push_resampled(&mut self, interleaved: &[f32], frames: usize) -> Result<()> {
        for f in 0..frames {
            let base = f * self.in_channels;
            let (left, right) = if self.in_channels == 1 {
                (interleaved[base], interleaved[base])
            } else {
                (interleaved[base], interleaved[base + 1])
            };
            self.pending_in[0].push(left);
            self.pending_in[1].push(right);
        }

        let n = self.in_chunk_frames;
        let Self {
            resampler,
            pending_in,
            pending_out,
            chunk_out,
            ..
        } = self;
        let resampler = resampler.as_mut().expect("checked by caller");

        while pending_in[0].len() >= n {
            let (left, right) = (&pending_in[0][..n], &pending_in[1][..n]);
            let (first, rest) = chunk_out.split_at_mut(1);
            let out_l = &mut first[0];
            let out_r = &mut rest[0];
            let (_used, produced) = resampler.process_into_buffer(
                &[left, right],
                &mut [out_l.as_mut_slice(), out_r.as_mut_slice()],
                None,
            )?;

            pending_out.reserve(produced * 2);
            for i in 0..produced {
                pending_out.push(chunk_out[0][i]);
                pending_out.push(chunk_out[1][i]);
            }
            pending_in[0].drain(..n);
            pending_in[1].drain(..n);
        }
        Ok(())
    }

    fn take_ready_frames(&mut self, pool: &BufferPool) -> Vec<Vec<f32>> {
        let needed = self.frame_samples_out * 2;
        let mut ready = Vec::new();
        while self.pending_out.len().saturating_sub(self.out_start) >= needed {
            let start = self.out_start;
            let mut frame = pool.take();
            frame.extend_from_slice(&self.pending_out[start..start + needed]);
            ready.push(frame);
            self.out_start += needed;
        }

        if self.out_start >= self.pending_out.len() {
            self.pending_out.clear();
            self.out_start = 0;
        } else if self.out_start >= COMPACT_AFTER_SAMPLES {
            self.pending_out.drain(..self.out_start);
            self.out_start = 0;
        }
        ready
    }

    pub fn input_rate(&self) -> u32 {
        self.in_rate
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resampler_44100_to_48000_produces_expected_frame_size() {
        let pool = BufferPool::default();
        let mut r = AudioResampler::new(44_100, 2, 20).unwrap();
        // Feed 100ms of 44.1kHz stereo audio
        let input = vec![0.1f32; 4410 * 2];
        let frames = r.push(&input, &pool).unwrap();
        assert!(!frames.is_empty());
        for f in frames {
            assert_eq!(f.len(), 960 * 2);
        }
    }

    #[test]
    fn resampler_48k_path_interleaves_stereo_and_duplicates_mono() {
        let pool = BufferPool::default();
        let mut stereo = AudioResampler::new(48_000, 2, 20).unwrap();
        let input: Vec<f32> = (0..960).flat_map(|i| [i as f32, -(i as f32)]).collect();
        let frames = stereo.push(&input, &pool).unwrap();
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].len(), 960 * 2);
        assert_eq!(frames[0][0], 0.0);
        assert_eq!(frames[0][1], -0.0);
        assert_eq!(frames[0][2], 1.0);
        assert_eq!(frames[0][3], -1.0);

        let mut mono = AudioResampler::new(48_000, 1, 20).unwrap();
        let input: Vec<f32> = (0..960).map(|i| i as f32).collect();
        let frames = mono.push(&input, &pool).unwrap();
        assert_eq!(frames.len(), 1);
        for pair in frames[0].as_chunks::<2>().0 {
            assert_eq!(pair[0], pair[1]);
        }
    }

    #[test]
    fn resampler_carries_partial_frames_across_pushes() {
        let pool = BufferPool::default();
        let mut r = AudioResampler::new(48_000, 2, 20).unwrap();
        let half = vec![0.25f32; 480 * 2];
        assert!(r.push(&half, &pool).unwrap().is_empty());
        let frames = r.push(&half, &pool).unwrap();
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].len(), 960 * 2);
    }
}
