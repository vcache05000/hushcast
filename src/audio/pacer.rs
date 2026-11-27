use super::opus::OpusAudioEncoder;
use super::pcm::Pcm16Encoder;
use super::resampler::AudioResampler;
use super::AudioEncoder;
use crate::auth::pairing::PairingManager;
use crate::capture::CapturedAudio;
use crate::crypto::e2e::{SessionCrypto, CODEC_OPUS, CODEC_PCM16};
use bytes::Bytes;
use rand::RngCore;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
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
/// - Encodes & encrypts once per active codec (`opus_subs > 0`, `pcm_subs > 0`) into `Arc<Bytes>`.
/// - Sends an authenticated heartbeat every 2 s (100 ticks).
#[allow(clippy::too_many_arguments)]
pub fn spawn_paced_pipeline(
    mut cap_rx: mpsc::Receiver<CapturedAudio>,
    opus_tx: broadcast::Sender<Arc<Bytes>>,
    pcm_tx: broadcast::Sender<Arc<Bytes>>,
    opus_subs: Arc<AtomicUsize>,
    pcm_subs: Arc<AtomicUsize>,
    session_crypto: Arc<Mutex<SessionCrypto>>,
    pairing: Arc<Mutex<PairingManager>>,
    nonce_prefix: Arc<Mutex<[u8; 4]>>,
    capture_buffer_ms: u16,
) -> tokio::task::JoinHandle<()> {
    let max_capture_queue_frames = (capture_buffer_ms as usize).div_ceil(FRAME_MS as usize).max(1);
    tokio::spawn(async move {
        let mut resampler: Option<AudioResampler> = None;
        let mut opus_enc = OpusAudioEncoder::new().ok();
        let mut pcm_enc = Pcm16Encoder;
        let mut capture_queue: VecDeque<Vec<f32>> = VecDeque::with_capacity(max_capture_queue_frames + 1);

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
                    let need_new = resampler
                        .as_ref()
                        .map(|r| r.input_rate() != chunk.sample_rate)
                        .unwrap_or(true);
                    if need_new {
                        match AudioResampler::new(chunk.sample_rate, chunk.channels, FRAME_MS) {
                            Ok(r) => resampler = Some(r),
                            Err(e) => {
                                error!(error = %e, "Failed to initialize resampler");
                                continue;
                            }
                        }
                    }
                    if let Some(r) = resampler.as_mut() {
                        match r.push(&chunk.samples) {
                            Ok(frames) => {
                                for f in frames {
                                    while capture_queue.len() >= max_capture_queue_frames {
                                        capture_queue.pop_front();
                                    }
                                    capture_queue.push_back(f);
                                }
                            }
                            Err(e) => error!(error = %e, "Resample error"),
                        }
                    }
                }
                _ = pace_tick.tick() => {
                    tick_count += 1;
                    let frame = capture_queue
                        .pop_front()
                        .unwrap_or_else(|| vec![0.0f32; STEREO_SAMPLES_PER_FRAME]);

                    let need_opus = opus_subs.load(Ordering::Relaxed) > 0 && opus_enc.is_some();
                    let need_pcm = pcm_subs.load(Ordering::Relaxed) > 0;
                    let capture_ts_us = start_time.elapsed().as_micros() as u64;

                    let opus_payload = if need_opus {
                        opus_enc.as_mut().and_then(|e| e.encode(&frame).ok())
                    } else {
                        None
                    };
                    let pcm_payload = if need_pcm {
                        pcm_enc.encode(&frame).ok()
                    } else {
                        None
                    };

                    // Prepend 8-byte capture timestamp (us) to payload for latency tracking.
                    let opus_with_ts = opus_payload.map(|p| {
                        let mut v = Vec::with_capacity(8 + p.len());
                        v.extend_from_slice(&capture_ts_us.to_be_bytes());
                        v.extend_from_slice(&p);
                        v
                    });
                    let pcm_with_ts = pcm_payload.map(|p| {
                        let mut v = Vec::with_capacity(8 + p.len());
                        v.extend_from_slice(&capture_ts_us.to_be_bytes());
                        v.extend_from_slice(&p);
                        v
                    });

                    let send_hb = tick_count.is_multiple_of(100); // every 2.0 s

                    let (rekey_pkt, opus_pkt, pcm_pkt, hb_pkt) = {
                        let mut sc = session_crypto.lock().unwrap();
                        let need_rekey = sc.current_counter() >= MAX_FRAMES_BEFORE_REKEY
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

                        let op = opus_with_ts
                            .as_deref()
                            .and_then(|p| sc.encrypt_audio_frame(CODEC_OPUS, p).ok());
                        let pp = pcm_with_ts
                            .as_deref()
                            .and_then(|p| sc.encrypt_audio_frame(CODEC_PCM16, p).ok());
                        let hb = if send_hb {
                            sc.encrypt_heartbeat_frame(0).ok()
                        } else {
                            None
                        };
                        (rekey_pkt, op, pp, hb)
                    };

                    if let Some(rp) = rekey_pkt {
                        let arc = Arc::new(Bytes::from(rp));
                        let _ = opus_tx.send(arc.clone());
                        let _ = pcm_tx.send(arc);
                    }
                    if let Some(op) = opus_pkt {
                        let _ = opus_tx.send(Arc::new(Bytes::from(op)));
                    }
                    if let Some(pp) = pcm_pkt {
                        let _ = pcm_tx.send(Arc::new(Bytes::from(pp)));
                    }
                    if let Some(hb) = hb_pkt {
                        let arc = Arc::new(Bytes::from(hb));
                        let _ = opus_tx.send(arc.clone());
                        let _ = pcm_tx.send(arc);
                    }
                }
            }
        }
    })
}
