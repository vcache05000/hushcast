#[cfg(windows)]
pub mod windows;

use anyhow::Result;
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

/// Handle keeping the capture stream alive; dropping it stops capture.
pub trait CaptureHandle: Send {}

/// OS-agnostic system audio loopback capture interface.
pub trait AudioCaptureBackend {
    fn list_output_devices(&self) -> Result<Vec<AudioDeviceInfo>>;
    fn start_loopback(
        &self,
        device_selector: Option<&str>,
        tx: mpsc::Sender<CapturedAudio>,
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
