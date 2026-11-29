#[cfg(windows)]
pub mod windows;

use anyhow::Result;
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;

/// Metadata describing an audio output device available for loopback capture.
#[derive(Debug, Clone)]
pub struct AudioDeviceInfo {
    pub index: usize,
    pub name: String,
    pub is_default: bool,
    pub sample_rate: u32,
    pub channels: u16,
}

/// Raw interleaved f32 audio chunk from the capture backend.
#[derive(Debug, Clone)]
pub struct CapturedAudio {
    pub samples: Vec<f32>,
    pub sample_rate: u32,
    pub channels: u16,
}

/// Small pool of reusable f32 sample buffers shared by the capture callback,
/// resampler, and pacer so the steady 20 ms loop stops allocating after warmup.
#[derive(Clone, Default)]
pub struct BufferPool {
    buffers: Arc<Mutex<Vec<Vec<f32>>>>,
}

impl BufferPool {
    const MAX_BUFFERS: usize = 16;

    /// Take a buffer (empty); allocates only when the pool is drained.
    pub fn take(&self) -> Vec<f32> {
        self.buffers.lock().unwrap().pop().unwrap_or_default()
    }

    /// Non-blocking variant for realtime audio callbacks: a contended pool
    /// simply falls back to a fresh allocation instead of blocking the callback.
    pub fn try_take(&self) -> Option<Vec<f32>> {
        self.buffers.try_lock().ok().and_then(|mut buffers| buffers.pop())
    }

    /// Return a buffer for reuse. Oversized/surplus buffers are dropped.
    pub fn recycle(&self, mut buffer: Vec<f32>) {
        buffer.clear();
        let mut buffers = self.buffers.lock().unwrap();
        if buffers.len() < Self::MAX_BUFFERS {
            buffers.push(buffer);
        }
    }
}

/// Handle keeping the capture stream alive; dropping it stops capture.
pub trait CaptureHandle: Send {}

/// OS-agnostic system audio loopback capture interface.
pub trait AudioCaptureBackend {
    fn list_output_devices(&self) -> Result<Vec<AudioDeviceInfo>>;
    fn start_loopback(
        &self,
        device_selector: Option<&str>,
        tx: mpsc::Sender<CapturedAudio>,
        pool: BufferPool,
    ) -> Result<(AudioDeviceInfo, Box<dyn CaptureHandle>)>;
}

/// Return the default platform capture backend.
pub fn default_backend() -> Box<dyn AudioCaptureBackend> {
    #[cfg(windows)]
    {
        Box::new(windows::WindowsCaptureBackend)
    }
    #[cfg(not(windows))]
    {
        compile_error!("Only Windows WASAPI loopback is implemented in this build")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buffer_pool_recycles_capacity_and_stays_empty() {
        let pool = BufferPool::default();
        assert!(pool.try_take().is_none());

        let mut buffer = pool.take();
        buffer.reserve(2048);
        buffer.extend_from_slice(&[0.5; 32]);
        let capacity = buffer.capacity();

        pool.recycle(buffer);
        let mut reused = pool.try_take().expect("recycled buffer available");
        assert!(reused.is_empty(), "recycled buffers must be cleared");
        assert!(reused.capacity() >= capacity);
        assert!(reused.capacity() >= 2048);

        // Borrowing the buffer again keeps it out of the pool.
        assert!(pool.try_take().is_none());
        reused.clear();
        pool.recycle(reused);
        assert!(pool.try_take().is_some());
    }
}
