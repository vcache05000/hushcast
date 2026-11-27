use super::{TARGET_CHANNELS, TARGET_SAMPLE_RATE};
use anyhow::Result;
use rubato::{
    Resampler, SincFixedIn, SincInterpolationParameters, SincInterpolationType, WindowFunction,
};

/// Resamples arbitrary-rate/channel interleaved f32 audio into fixed-size 48 kHz stereo frames.
pub struct AudioResampler {
    in_rate: u32,
    in_channels: usize,
    frame_samples_out: usize,
    resampler: Option<SincFixedIn<f32>>,
    in_chunk_frames: usize,
    pending_in: Vec<Vec<f32>>,
    pending_out: Vec<f32>,
}

impl AudioResampler {
    /// Create a new resampler targeting 48 kHz stereo with `frame_ms` (10 or 20 ms) output frames.
    pub fn new(in_rate: u32, in_channels: u16, frame_ms: u16) -> Result<Self> {
        let in_channels = in_channels.max(1) as usize;
        let frame_samples_out = (TARGET_SAMPLE_RATE as usize * frame_ms as usize) / 1000;

        if in_rate == TARGET_SAMPLE_RATE {
            return Ok(Self {
                in_rate,
                in_channels,
                frame_samples_out,
                resampler: None,
                in_chunk_frames: frame_samples_out,
                pending_in: vec![Vec::new(); TARGET_CHANNELS as usize],
                pending_out: Vec::new(),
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

        Ok(Self {
            in_rate,
            in_channels,
            frame_samples_out,
            resampler: Some(resampler),
            in_chunk_frames,
            pending_in: vec![Vec::new(); TARGET_CHANNELS as usize],
            pending_out: Vec::new(),
        })
    }

    /// Push interleaved input samples and return any complete 48 kHz stereo output frames.
    pub fn push(&mut self, interleaved: &[f32]) -> Result<Vec<Vec<f32>>> {
        let frames = interleaved.len() / self.in_channels;
        for f in 0..frames {
            let base = f * self.in_channels;
            let (l, r) = match self.in_channels {
                1 => (interleaved[base], interleaved[base]),
                _ => (interleaved[base], interleaved[base + 1]),
            };
            self.pending_in[0].push(l);
            self.pending_in[1].push(r);
        }

        if let Some(resampler) = &mut self.resampler {
            while self.pending_in[0].len() >= self.in_chunk_frames {
                let left: Vec<f32> = self.pending_in[0].drain(..self.in_chunk_frames).collect();
                let right: Vec<f32> = self.pending_in[1].drain(..self.in_chunk_frames).collect();
                let out_ch = resampler.process(&[left, right], None)?;
                let out_frames = out_ch[0].len();
                self.pending_out.reserve(out_frames * 2);
                for i in 0..out_frames {
                    self.pending_out.push(out_ch[0][i]);
                    self.pending_out.push(out_ch[1][i]);
                }
            }
        } else {
            // Fast-path: 48 kHz input, just interleave into pending_out.
            let count = self.pending_in[0].len();
            if count > 0 {
                self.pending_out.reserve(count * 2);
                for i in 0..count {
                    self.pending_out.push(self.pending_in[0][i]);
                    self.pending_out.push(self.pending_in[1][i]);
                }
                self.pending_in[0].clear();
                self.pending_in[1].clear();
            }
        }

        let needed = self.frame_samples_out * 2;
        let mut ready = Vec::new();
        while self.pending_out.len() >= needed {
            let frame: Vec<f32> = self.pending_out.drain(..needed).collect();
            ready.push(frame);
        }
        Ok(ready)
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
        let mut r = AudioResampler::new(44_100, 2, 20).unwrap();
        // Feed 100ms of 44.1kHz stereo audio
        let input = vec![0.1f32; 4410 * 2];
        let frames = r.push(&input).unwrap();
        assert!(!frames.is_empty());
        for f in frames {
            assert_eq!(f.len(), 960 * 2);
        }
    }
}
