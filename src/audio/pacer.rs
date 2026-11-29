use super::opus::OpusAudioEncoder;
use super::pcm::Pcm16Encoder;
use super::resampler::AudioResampler;
use super::AudioEncoder;
use crate::auth::pairing::PairingManager;
use crate::capture::{BufferPool, CapturedAudio};
use crate::crypto::e2e::{SessionCrypto, CODEC_OPUS, CODEC_PCM16};
use bytes::Bytes;
use rand::RngCore;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{broadcast, mpsc};
use tracing::{error, info};

/// Fixed 20 ms frame size at 48 kHz stereo = 960 stereo frames (1920 f32 samples).
pub const FRAME_MS: u16 = 20;
pub const STEREO_SAMPLES_PER_FRAME: usize = 960 * 2;

/// Spawns the steady 20 ms monotonically-paced audio pipeline.
///
/// - Absorbs capture bursts in a configurable smoothing buffer (`capture_buffer_ms`, default 30 ms).
/// - Emits exactly one frame every 20 ms (generating silence frames when capture is silent).
/// - Encodes & encrypts once per active codec (`opus_subs > 0`, `pcm_subs > 0`) into `Bytes`.
/// - Sends an authenticated heartbeat every 2 s (100 ticks).
///
/// Optional real-time telemetry updated by the 20 ms pacer loop.
#[derive(Default)]
pub struct PacerTelemetry {
    pub level_db_x100: AtomicI32,
    pub frames_sent: AtomicU64,
    pub capture_queue_drops: AtomicU64,
    /// Per-stage time/count pairs, drained by the 10 s metrics reporter.
    pub capture_ns: AtomicU64,
    pub capture_chunks: AtomicU64,
    pub encode_ns: AtomicU64,
    pub encode_ops: AtomicU64,
    pub encrypt_ns: AtomicU64,
    pub encrypt_ops: AtomicU64,
    pub send_ns: AtomicU64,
    pub send_ops: AtomicU64,
}

#[allow(clippy::too_many_arguments)]
pub fn spawn_paced_pipeline(
    cap_rx: mpsc::Receiver<CapturedAudio>,
    opus_tx: broadcast::Sender<Bytes>,
    pcm_tx: broadcast::Sender<Bytes>,
    opus_subs: Arc<AtomicUsize>,
    pcm_subs: Arc<AtomicUsize>,
    session_crypto: Arc<Mutex<SessionCrypto>>,
    pairing: Arc<Mutex<PairingManager>>,
    nonce_prefix: Arc<Mutex<[u8; 4]>>,
    capture_buffer_ms: u16,
    force_rekey: Arc<AtomicBool>,
    pool: BufferPool,
) -> tokio::task::JoinHandle<()> {
    spawn_paced_pipeline_with_telemetry(
        cap_rx,
        opus_tx,
        pcm_tx,
        opus_subs,
        pcm_subs,
        session_crypto,
        pairing,
        nonce_prefix,
        capture_buffer_ms,
        force_rekey,
        pool,
        Arc::new(PacerTelemetry::default()),
    )
}

#[allow(clippy::too_many_arguments)]
pub fn spawn_paced_pipeline_with_telemetry(
    mut cap_rx: mpsc::Receiver<CapturedAudio>,
    opus_tx: broadcast::Sender<Bytes>,
    pcm_tx: broadcast::Sender<Bytes>,
    opus_subs: Arc<AtomicUsize>,
    pcm_subs: Arc<AtomicUsize>,
    session_crypto: Arc<Mutex<SessionCrypto>>,
    pairing: Arc<Mutex<PairingManager>>,
    nonce_prefix: Arc<Mutex<[u8; 4]>>,
    capture_buffer_ms: u16,
    force_rekey: Arc<AtomicBool>,
    pool: BufferPool,
    telemetry: Arc<PacerTelemetry>,
) -> tokio::task::JoinHandle<()> {
    let max_capture_queue_frames = (capture_buffer_ms as usize).div_ceil(FRAME_MS as usize).max(1);
    tokio::spawn(async move {
        let mut resampler: Option<AudioResampler> = None;
        let mut opus_enc = OpusAudioEncoder::new().ok();
        let mut pcm_enc = Pcm16Encoder;
        let mut capture_queue: VecDeque<Vec<f32>> = VecDeque::with_capacity(max_capture_queue_frames + 1);

        // Reused buffers keep the 20 ms hot path allocation-free apart from the
        // single shared `Bytes` packet handed to the broadcast channels.
        let mut opus_scratch: Vec<u8> = Vec::with_capacity(4000);
        let mut pcm_scratch: Vec<u8> = Vec::with_capacity(STEREO_SAMPLES_PER_FRAME * 2);
        let mut opus_pkt: Vec<u8> = Vec::with_capacity(4096);
        let mut pcm_pkt: Vec<u8> = Vec::with_capacity(STEREO_SAMPLES_PER_FRAME * 2 + 64);
        const SILENCE: [f32; STEREO_SAMPLES_PER_FRAME] = [0.0; STEREO_SAMPLES_PER_FRAME];

        let start_time = Instant::now();
        let mut last_rekey = Instant::now();
        let rekey_interval = Duration::from_secs(3600);
        const MAX_FRAMES_BEFORE_REKEY: u64 = 1u64 << 32;

        let mut pace_tick = tokio::time::interval(Duration::from_millis(FRAME_MS as u64));
        pace_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut tick_count: u64 = 0;

        loop {
            tokio::select! {
                maybe_chunk = cap_rx.recv() => {
                    let Some(chunk) = maybe_chunk else {
                        break;
                    };
                    let capture_start = Instant::now();
                    let need_new = resampler
                        .as_ref()
                        .map(|r| r.input_rate() != chunk.sample_rate)
                        .unwrap_or(true);
                    let mut resample_ok = true;
                    if need_new {
                        match AudioResampler::new(chunk.sample_rate, chunk.channels, FRAME_MS) {
                            Ok(r) => resampler = Some(r),
                            Err(e) => {
                                error!(error = %e, "Failed to initialize resampler");
                                resample_ok = false;
                            }
                        }
                    }
                    if resample_ok {
                        if let Some(r) = resampler.as_mut() {
                            match r.push(&chunk.samples, &pool) {
                                Ok(frames) => {
                                    for f in frames {
                                        while capture_queue.len() >= max_capture_queue_frames {
                                            capture_queue.pop_front();
                                            telemetry.capture_queue_drops.fetch_add(1, Ordering::Relaxed);
                                        }
                                        capture_queue.push_back(f);
                                    }
                                }
                                Err(e) => error!(error = %e, "Resample error"),
                            }
                        }
                    }
                    telemetry
                        .capture_ns
                        .fetch_add(capture_start.elapsed().as_nanos() as u64, Ordering::Relaxed);
                    telemetry.capture_chunks.fetch_add(1, Ordering::Relaxed);
                    // Return the capture chunk's Vec to the pool for the audio callback.
                    pool.recycle(chunk.samples);
                }
                _ = pace_tick.tick() => {
                    tick_count += 1;
                    let captured = capture_queue.pop_front();
                    let frame: &[f32] = captured.as_deref().unwrap_or(&SILENCE);

                    let peak = frame.iter().fold(0.0f32, |m, &s| m.max(s.abs()));
                    let db = if peak <= 1e-6 {
                        -60.0
                    } else {
                        (20.0 * peak.log10()).clamp(-60.0, 0.0)
                    };
                    telemetry.level_db_x100.store((db * 100.0) as i32, Ordering::Relaxed);
                    telemetry.frames_sent.fetch_add(1, Ordering::Relaxed);

                    let need_opus = opus_subs.load(Ordering::Relaxed) > 0 && opus_enc.is_some();
                    let need_pcm = pcm_subs.load(Ordering::Relaxed) > 0;
                    let capture_ts_us = start_time.elapsed().as_micros() as u64;

                    let mut opus_ready = false;
                    let mut pcm_ready = false;
                    if need_opus || need_pcm {
                        let encode_start = Instant::now();
                        if need_opus {
                            if let Some(enc) = opus_enc.as_mut() {
                                match enc.encode_into(frame, &mut opus_scratch) {
                                    Ok(()) => opus_ready = true,
                                    Err(e) => error!(error = %e, "Opus encode failed"),
                                }
                            }
                        }
                        if need_pcm {
                            pcm_ready = pcm_enc.encode_into(frame, &mut pcm_scratch).is_ok();
                        }
                        telemetry
                            .encode_ns
                            .fetch_add(encode_start.elapsed().as_nanos() as u64, Ordering::Relaxed);
                        telemetry.encode_ops.fetch_add(1, Ordering::Relaxed);
                    }

                    // The encoded payloads now own their copies; return the frame buffer.
                    if let Some(buffer) = captured {
                        pool.recycle(buffer);
                    }

                    let send_hb = tick_count.is_multiple_of(100); // every 2.0 s

                    let crypto_start = Instant::now();
                    let (rekey_pkt, opus_ok, pcm_ok, hb_pkt) = {
                        let mut sc = session_crypto.lock().unwrap();
                        let need_rekey = force_rekey.swap(false, Ordering::SeqCst)
                            || sc.current_counter() >= MAX_FRAMES_BEFORE_REKEY
                            || last_rekey.elapsed() >= rekey_interval;
                        let rekey_pkt = if need_rekey {
                            let mut new_key = [0u8; 32];
                            let mut new_prefix = [0u8; 4];
                            let mut sid_bytes = [0u8; 4];
                            rand::rngs::OsRng.fill_bytes(&mut new_key);
                            rand::rngs::OsRng.fill_bytes(&mut new_prefix);
                            rand::rngs::OsRng.fill_bytes(&mut sid_bytes);
                            let new_sid = u32::from_be_bytes(sid_bytes);
                            let rp = sc.encrypt_rekey_frame(&new_key, &new_prefix, new_sid).ok();
                            sc.rotate(new_key, new_prefix, new_sid);
                            pairing.lock().unwrap().set_session_key(new_key);
                            *nonce_prefix.lock().unwrap() = new_prefix;
                            last_rekey = Instant::now();
                            info!("Rotated AES-256-GCM session key");
                            rp
                        } else {
                            None
                        };

                        let opus_ok = opus_ready
                            && sc
                                .encrypt_audio_frame_into(
                                    CODEC_OPUS,
                                    capture_ts_us,
                                    &opus_scratch,
                                    &mut opus_pkt,
                                )
                                .is_ok();
                        let pcm_ok = pcm_ready
                            && sc
                                .encrypt_audio_frame_into(
                                    CODEC_PCM16,
                                    capture_ts_us,
                                    &pcm_scratch,
                                    &mut pcm_pkt,
                                )
                                .is_ok();
                        let hb = if send_hb {
                            sc.encrypt_heartbeat_frame(0).ok()
                        } else {
                            None
                        };
                        (rekey_pkt, opus_ok, pcm_ok, hb)
                    };
                    telemetry
                        .encrypt_ns
                        .fetch_add(crypto_start.elapsed().as_nanos() as u64, Ordering::Relaxed);
                    telemetry.encrypt_ops.fetch_add(1, Ordering::Relaxed);

                    let send_start = Instant::now();
                    if let Some(rp) = rekey_pkt {
                        let pkt = Bytes::from(rp);
                        let _ = opus_tx.send(pkt.clone());
                        let _ = pcm_tx.send(pkt);
                    }
                    if opus_ok {
                        let _ = opus_tx.send(Bytes::copy_from_slice(&opus_pkt));
                    }
                    if pcm_ok {
                        let _ = pcm_tx.send(Bytes::copy_from_slice(&pcm_pkt));
                    }
                    if let Some(hb) = hb_pkt {
                        let pkt = Bytes::from(hb);
                        let _ = opus_tx.send(pkt.clone());
                        let _ = pcm_tx.send(pkt);
                    }
                    telemetry
                        .send_ns
                        .fetch_add(send_start.elapsed().as_nanos() as u64, Ordering::Relaxed);
                    telemetry.send_ops.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
    })
}
