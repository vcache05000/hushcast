use super::{AudioCaptureBackend, AudioDeviceInfo, BufferPool, CaptureHandle, CapturedAudio};
use anyhow::{anyhow, Context, Result};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::SampleFormat;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio::sync::mpsc;
use tracing::{info, warn};

/// Windows WASAPI loopback backend: uses `cpal` if loopback is supported on the chosen
/// output device, otherwise falls back to the `wasapi` crate.
pub struct WindowsCaptureBackend;

struct ThreadCaptureHandle {
    stop: Arc<AtomicBool>,
    join: Option<std::thread::JoinHandle<()>>,
}

impl Drop for ThreadCaptureHandle {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

impl CaptureHandle for ThreadCaptureHandle {}

impl AudioCaptureBackend for WindowsCaptureBackend {
    fn list_output_devices(&self) -> Result<Vec<AudioDeviceInfo>> {
        let host = cpal::default_host();
        let default_name = host
            .default_output_device()
            .and_then(|d| d.name().ok());

        let mut out = Vec::new();
        for (idx, dev) in host.output_devices()?.enumerate() {
            let name = dev.name().unwrap_or_else(|_| format!("Output Device #{idx}"));
            let cfg = dev.default_output_config().ok();
            let sample_rate = cfg.as_ref().map(|c| c.sample_rate().0).unwrap_or(48_000);
            let channels = cfg.as_ref().map(|c| c.channels()).unwrap_or(2);
            let is_default = default_name.as_deref() == Some(name.as_str());
            out.push(AudioDeviceInfo {
                index: idx,
                name,
                is_default,
                sample_rate,
                channels,
            });
        }
        Ok(out)
    }

    fn start_loopback(
        &self,
        device_selector: Option<&str>,
        tx: mpsc::Sender<CapturedAudio>,
        pool: BufferPool,
    ) -> Result<(AudioDeviceInfo, Box<dyn CaptureHandle>)> {
        let devices = self.list_output_devices()?;
        let chosen = select_device(&devices, device_selector)?;

        // Try cpal loopback first (cpal supports WASAPI loopback by opening an input stream on an output device).
        match start_cpal_loopback(&chosen, tx.clone(), pool.clone()) {
            Ok(handle) => {
                info!(device = %chosen.name, rate = chosen.sample_rate, channels = chosen.channels, "Started WASAPI loopback via cpal");
                return Ok((chosen, handle));
            }
            Err(err) => {
                warn!(error = %err, device = %chosen.name, "cpal loopback failed, falling back to wasapi crate");
            }
        }

        let (info, handle) = start_wasapi_crate_loopback(&chosen, tx, pool)?;
        info!(device = %info.name, rate = info.sample_rate, channels = info.channels, "Started WASAPI loopback via wasapi crate");
        Ok((info, handle))
    }
}

fn select_device(devices: &[AudioDeviceInfo], selector: Option<&str>) -> Result<AudioDeviceInfo> {
    if devices.is_empty() {
        return Err(anyhow!("No audio output devices found"));
    }
    match selector {
        None => devices
            .iter()
            .find(|d| d.is_default)
            .cloned()
            .or_else(|| devices.first().cloned())
            .ok_or_else(|| anyhow!("No default audio output device")),
        Some(sel) => {
            if let Ok(idx) = sel.parse::<usize>() {
                if let Some(d) = devices.iter().find(|d| d.index == idx) {
                    return Ok(d.clone());
                }
            }
            let lower = sel.to_lowercase();
            devices
                .iter()
                .find(|d| d.name.to_lowercase().contains(&lower))
                .cloned()
                .ok_or_else(|| anyhow!("No audio output device matching '{sel}'"))
        }
    }
}

fn start_cpal_loopback(
    chosen: &AudioDeviceInfo,
    tx: mpsc::Sender<CapturedAudio>,
    pool: BufferPool,
) -> Result<Box<dyn CaptureHandle>> {
    let host = cpal::default_host();
    let device = host
        .output_devices()?
        .nth(chosen.index)
        .ok_or_else(|| anyhow!("Output device index {} disappeared", chosen.index))?;

    let config = device
        .default_output_config()
        .context("device has no default output config")?;
    let sample_rate = config.sample_rate().0;
    let channels = config.channels();
    let sample_format = config.sample_format();
    let stream_config: cpal::StreamConfig = config.into();

    let stop = Arc::new(AtomicBool::new(false));
    let stop_thread = stop.clone();

    let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<Result<()>>(1);

    let join = std::thread::Builder::new()
        .name("cpal-loopback".to_string())
        .spawn(move || {
            let err_cb = |err| {
                warn!(error = %err, "cpal loopback stream error");
            };

            let build_res = match sample_format {
                SampleFormat::F32 => device.build_input_stream(
                    &stream_config,
                    move |data: &[f32], _| {
                        let mut samples = pool.try_take().unwrap_or_default();
                        samples.extend_from_slice(data);
                        let _ = tx.try_send(CapturedAudio {
                            samples,
                            sample_rate,
                            channels,
                        });
                    },
                    err_cb,
                    None,
                ),
                SampleFormat::I16 => device.build_input_stream(
                    &stream_config,
                    move |data: &[i16], _| {
                        let mut samples = pool.try_take().unwrap_or_default();
                        samples.extend(data.iter().map(|&s| s as f32 / 32768.0));
                        let _ = tx.try_send(CapturedAudio {
                            samples,
                            sample_rate,
                            channels,
                        });
                    },
                    err_cb,
                    None,
                ),
                SampleFormat::U16 => device.build_input_stream(
                    &stream_config,
                    move |data: &[u16], _| {
                        let mut samples = pool.try_take().unwrap_or_default();
                        samples.extend(
                            data.iter()
                                .map(|&s| (s as f32 - 32768.0) / 32768.0),
                        );
                        let _ = tx.try_send(CapturedAudio {
                            samples,
                            sample_rate,
                            channels,
                        });
                    },
                    err_cb,
                    None,
                ),
                other => {
                    let _ = ready_tx.send(Err(anyhow!("Unsupported cpal sample format: {other:?}")));
                    return;
                }
            };

            let stream = match build_res {
                Ok(s) => s,
                Err(e) => {
                    let _ = ready_tx.send(Err(anyhow!("cpal build_input_stream failed: {e}")));
                    return;
                }
            };

            if let Err(e) = stream.play() {
                let _ = ready_tx.send(Err(anyhow!("cpal stream.play failed: {e}")));
                return;
            }

            let _ = ready_tx.send(Ok(()));

            while !stop_thread.load(Ordering::Relaxed) {
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            drop(stream);
        })?;

    match ready_rx.recv() {
        Ok(Ok(())) => Ok(Box::new(ThreadCaptureHandle {
            stop,
            join: Some(join),
        })),
        Ok(Err(e)) => {
            stop.store(true, Ordering::SeqCst);
            let _ = join.join();
            Err(e)
        }
        Err(e) => {
            stop.store(true, Ordering::SeqCst);
            let _ = join.join();
            Err(anyhow!("cpal loopback thread exited unexpectedly: {e}"))
        }
    }
}

fn start_wasapi_crate_loopback(
    chosen: &AudioDeviceInfo,
    tx: mpsc::Sender<CapturedAudio>,
    pool: BufferPool,
) -> Result<(AudioDeviceInfo, Box<dyn CaptureHandle>)> {
    let stop = Arc::new(AtomicBool::new(false));
    let stop_thread = stop.clone();
    let chosen_clone = chosen.clone();
    let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<Result<AudioDeviceInfo>>(1);

    let join = std::thread::Builder::new()
        .name("wasapi-loopback".to_string())
        .spawn(move || {
            if let Err(e) = wasapi_loopback_loop(chosen_clone, tx, pool, stop_thread, &ready_tx) {
                let _ = ready_tx.send(Err(e));
            }
        })?;

    match ready_rx.recv() {
        Ok(Ok(info)) => Ok((
            info,
            Box::new(ThreadCaptureHandle {
                stop,
                join: Some(join),
            }),
        )),
        Ok(Err(e)) => {
            stop.store(true, Ordering::SeqCst);
            let _ = join.join();
            Err(e)
        }
        Err(e) => {
            stop.store(true, Ordering::SeqCst);
            let _ = join.join();
            Err(anyhow!("wasapi loopback thread exited unexpectedly: {e}"))
        }
    }
}

fn wasapi_loopback_loop(
    chosen: AudioDeviceInfo,
    tx: mpsc::Sender<CapturedAudio>,
    pool: BufferPool,
    stop: Arc<AtomicBool>,
    ready_tx: &std::sync::mpsc::SyncSender<Result<AudioDeviceInfo>>,
) -> Result<()> {
    wasapi::initialize_mta().ok().map_err(|e| anyhow!("wasapi initialize_mta: {e:?}"))?;

    let device = if chosen.is_default {
        wasapi::get_default_device(&wasapi::Direction::Render)
            .map_err(|e| anyhow!("get_default_device: {e:?}"))?
    } else {
        let collection = wasapi::DeviceCollection::new(&wasapi::Direction::Render)
            .map_err(|e| anyhow!("DeviceCollection::new: {e:?}"))?;
        let mut found = None;
        for i in 0..collection.get_nbr_devices().unwrap_or(0) {
            if let Ok(d) = collection.get_device_at_index(i) {
                if d.get_friendlyname().ok().as_deref() == Some(chosen.name.as_str()) {
                    found = Some(d);
                    break;
                }
            }
        }
        match found {
            Some(d) => d,
            None => wasapi::get_default_device(&wasapi::Direction::Render)
                .map_err(|e| anyhow!("get_default_device fallback: {e:?}"))?,
        }
    };

    let mut audio_client = device
        .get_iaudioclient()
        .map_err(|e| anyhow!("get_iaudioclient: {e:?}"))?;
    let desired_format = wasapi::WaveFormat::new(
        32,
        32,
        &wasapi::SampleType::Float,
        48_000,
        2,
        None,
    );
    let blockalign = desired_format.get_blockalign();
    let (_def_time, min_time) = audio_client
        .get_periods()
        .map_err(|e| anyhow!("get_periods: {e:?}"))?;

    audio_client
        .initialize_client(
            &desired_format,
            min_time,
            &wasapi::Direction::Capture,
            &wasapi::ShareMode::Shared,
            true,
        )
        .map_err(|e| anyhow!("initialize_client loopback: {e:?}"))?;

    let h_event = audio_client
        .set_get_eventhandle()
        .map_err(|e| anyhow!("set_get_eventhandle: {e:?}"))?;
    let capture_client = audio_client
        .get_audiocaptureclient()
        .map_err(|e| anyhow!("get_audiocaptureclient: {e:?}"))?;

    audio_client
        .start_stream()
        .map_err(|e| anyhow!("start_stream: {e:?}"))?;

    let mut actual_info = chosen;
    actual_info.sample_rate = 48_000;
    actual_info.channels = 2;
    let _ = ready_tx.send(Ok(actual_info));

    let mut sample_queue = std::collections::VecDeque::new();
    while !stop.load(Ordering::Relaxed) {
        if h_event.wait_for_event(50).is_err() {
            // Timeout when no audio is playing; continue checking stop flag.
            continue;
        }
        let _ = capture_client.read_from_device_to_deque(&mut sample_queue);
        let byte_count = (sample_queue.len() / blockalign as usize) * blockalign as usize;
        if byte_count > 0 {
            // Bulk-convert the deque's contiguous region instead of popping byte by byte.
            let contiguous = sample_queue.make_contiguous();
            let mut samples = pool.try_take().unwrap_or_default();
            samples.reserve(byte_count / 4);
            samples.extend(
                contiguous[..byte_count]
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .map(|bytes| f32::from_le_bytes(*bytes)),
            );
            sample_queue.drain(..byte_count);
            let _ = tx.try_send(CapturedAudio {
                samples,
                sample_rate: 48_000,
                channels: 2,
            });
        }
    }

    let _ = audio_client.stop_stream();
    Ok(())
}
