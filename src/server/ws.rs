use super::{ServerControl, ServerState};
use crate::audio::jitter::JitterMode;
use crate::auth::pairing::{AuthError, AuthOutcome, REVOKED_GENERATION};
use crate::config::CodecKind;
use crate::crypto::e2e::{
    decrypt_and_verify, ClientModeUpdate, ClientStatsReport, SessionCrypto, CODEC_OPUS,
    CODEC_PCM16, MSG_CLIENT_MODE, MSG_CLIENT_STATS,
};
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{ConnectInfo, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::IntoResponse;
use base64::{engine::general_purpose::STANDARD as BASE64_STD, Engine};
use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use rand::Rng;
use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{broadcast, oneshot, Notify};
use tracing::{debug, info, warn};

const WS_PING_INTERVAL: Duration = Duration::from_secs(2);
const WS_DEAD_TIMEOUT: Duration = Duration::from_secs(10);

/// Per-client send queue with mode-dependent depth limit that drops oldest frames on overflow.
pub struct ClientSendQueue {
    ctrl_queue: VecDeque<Message>,
    audio_queue: VecDeque<Bytes>,
    max_frames: usize,
    closed: bool,
}

impl ClientSendQueue {
    pub fn new(mode: JitterMode) -> Self {
        Self {
            ctrl_queue: VecDeque::with_capacity(8),
            audio_queue: VecDeque::with_capacity(mode.max_queue_frames() + 1),
            max_frames: mode.max_queue_frames(),
            closed: false,
        }
    }

    pub fn max_frames(&self) -> usize {
        self.max_frames
    }

    pub fn audio_len(&self) -> usize {
        self.audio_queue.len()
    }

    /// Update the queue depth limit when the client switches buffer mode; trims oldest if over limit.
    pub fn set_mode(&mut self, mode: JitterMode) -> usize {
        self.max_frames = mode.max_queue_frames();
        let mut dropped = 0;
        while self.audio_queue.len() > self.max_frames {
            self.audio_queue.pop_front();
            dropped += 1;
        }
        dropped
    }

    /// Enqueue an audio frame, dropping the oldest frame(s) if at or above `max_frames`.
    pub fn push_audio(&mut self, frame: Bytes) -> usize {
        let mut dropped = 0;
        while self.audio_queue.len() >= self.max_frames {
            self.audio_queue.pop_front();
            dropped += 1;
        }
        self.audio_queue.push_back(frame);
        dropped
    }

    pub fn push_ctrl(&mut self, msg: Message) {
        self.ctrl_queue.push_back(msg);
    }

    /// Enqueue an encrypted resync frame in-order at the back of the audio queue
    /// so its monotonic AES-GCM counter is never delivered ahead of older queued frames.
    pub fn push_resync(&mut self, pkt: Vec<u8>) {
        self.audio_queue.push_back(Bytes::from(pkt));
    }

    pub fn pop_next(&mut self) -> Option<Message> {
        if let Some(m) = self.ctrl_queue.pop_front() {
            return Some(m);
        }
        self.audio_queue.pop_front().map(Message::Binary)
    }
}

/// WebSocket upgrade handler enforcing Origin validation, rate-limited token/resume auth,
/// grace-period resume, fixed per-connection codec negotiation, and `--max-clients`.
pub async fn ws_handler(
    ws: WebSocketUpgrade,
    headers: HeaderMap,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    State(state): State<ServerState>,
) -> impl IntoResponse {
    let origin = headers
        .get(header::ORIGIN)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if !state.allowed_origins.iter().any(|allowed| allowed == origin) {
        warn!(code = "WS_ORIGIN_REJECTED", %peer, origin, "[AUTH_REJECTED] Invalid or missing Origin");
        return (StatusCode::FORBIDDEN, "Invalid Origin").into_response();
    }

    let protocols_hdr = headers
        .get(header::SEC_WEBSOCKET_PROTOCOL)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let credential = protocols_hdr
        .split(',')
        .map(str::trim)
        .find(|p| p.starts_with("resume."))
        .unwrap_or("");

    // Client states supported codecs in subprotocol: `codecs.opus-pcm` or `codecs.pcm`.
    let client_supports_opus = protocols_hdr
        .split(',')
        .map(str::trim)
        .find(|p| p.starts_with("codecs."))
        .map(|p| p.contains("opus"))
        .unwrap_or(true);

    // Client states initial buffer mode in subprotocol: `mode.auto`, `mode.min_40`, etc.
    let requested_mode = protocols_hdr
        .split(',')
        .map(str::trim)
        .find_map(|p| p.strip_prefix("mode."))
        .and_then(JitterMode::from_wire_str)
        .unwrap_or(JitterMode::Auto);
    // A PC-configured default overrides the phone's saved mode for new connections.
    let initial_mode = state
        .default_mode
        .lock()
        .unwrap()
        .unwrap_or(requested_mode);

    let pref_opus = state.preferred_codec.load(Ordering::Relaxed) == 1;
    let chosen_codec = if pref_opus && client_supports_opus {
        CodecKind::Opus
    } else {
        CodecKind::Pcm
    };

    let auth_outcome = {
        let mut pairing = state.pairing.lock().unwrap();
        match pairing.authenticate(peer.ip(), credential) {
            Ok(outcome) => outcome,
            Err(err) => {
                let status = if matches!(err, AuthError::Disconnected { .. }) {
                    StatusCode::SERVICE_UNAVAILABLE
                } else {
                    StatusCode::UNAUTHORIZED
                };
                return (status, format!("{}:{}", err.code(), err.message())).into_response();
            }
        }
    };

    let replaced_active = matches!(
        &auth_outcome,
        AuthOutcome::Resumed {
            replaced_active: true,
            ..
        }
    );
    if !replaced_active {
        let prev = state.active_clients.fetch_add(1, Ordering::SeqCst);
        if prev >= state.max_clients {
            state.active_clients.fetch_sub(1, Ordering::SeqCst);
            let AuthOutcome::Resumed { client_id, generation, .. } = &auth_outcome;
            state
                .pairing
                .lock()
                .unwrap()
                .mark_disconnected(client_id, *generation, "max_clients");
            warn!(code = "WS_MAX_CLIENTS", %peer, max = state.max_clients, "Rejected client: max_clients reached");
            return (StatusCode::SERVICE_UNAVAILABLE, "Max clients reached").into_response();
        }
    }

    let ws = if protocols_hdr.contains("hushcast-v1") {
        ws.protocols(["hushcast-v1"])
    } else {
        ws
    };

    ws.on_upgrade(move |socket| {
        handle_socket(socket, peer, state, auth_outcome, chosen_codec, initial_mode)
    })
}

async fn handle_socket(
    socket: WebSocket,
    peer: SocketAddr,
    state: ServerState,
    auth: AuthOutcome,
    chosen_codec: CodecKind,
    initial_mode: JitterMode,
) {
    let (client_id, generation, mut replace_rx) = match &auth {
        AuthOutcome::Resumed {
            client_id,
            generation,
            replace_rx,
            ..
        } => (client_id.clone(), *generation, replace_rx.clone()),
    };

    let (codec_id, codec_label, mut rx, sub_counter) = match chosen_codec {
        CodecKind::Opus => {
            state.opus_subs.fetch_add(1, Ordering::Relaxed);
            (
                CODEC_OPUS,
                "Opus stereo 128 kbps",
                state.opus_tx.subscribe(),
                state.opus_subs.clone(),
            )
        }
        CodecKind::Pcm => {
            state.pcm_subs.fetch_add(1, Ordering::Relaxed);
            (
                CODEC_PCM16,
                "PCM stereo 1536 kbps",
                state.pcm_tx.subscribe(),
                state.pcm_subs.clone(),
            )
        }
    };

    info!(
        code = "WS_CONNECTED",
        ip = %peer.ip(),
        client_id = %client_id,
        codec = codec_label,
        mode = initial_mode.as_wire_str(),
        queue_limit_ms = initial_mode.queue_limit_ms(),
        "[WS_CONNECTED] Client connected from {}",
        peer.ip()
    );
    if state.notify_on_connect {
        println!("[NOTIFY] Client connected from {}", peer.ip());
    }
    state.pairing.lock().unwrap().update_client_runtime(
        &client_id,
        Some(initial_mode.as_wire_str()),
        Some(if codec_id == CODEC_OPUS { "Opus" } else { "PCM" }),
        None,
        Some(0),
    );

    let (mut sender, mut receiver) = socket.split();
    let mut kick_rx = state.kick_rx.clone();
    let initial_kick = *kick_rx.borrow_and_update();
    let mut control_rx = state.control_tx.subscribe();
    let _ = replace_rx.borrow_and_update();

    let (nonce_prefix, stream_id) = {
        let p = *state.nonce_prefix.lock().unwrap();
        let sid = state.session_crypto.lock().unwrap().stream_id();
        (p, sid)
    };
    let session_key_b64 = BASE64_STD.encode(state.pairing.lock().unwrap().session_key());
    let nonce_prefix_b64 = BASE64_STD.encode(nonce_prefix);
    let stats_prefix = SessionCrypto::client_stats_prefix(&nonce_prefix);
    let volume_pct = state.volume_pct.load(Ordering::Relaxed);
    let muted = state.muted.load(Ordering::Relaxed);
    let lock_buffer_mode = state.lock_mode.load(Ordering::Relaxed);

    let hello = serde_json::json!({
        "type": "hello",
        "sampleRate": 48000,
        "channels": 2,
        "frameMs": 20,
        "codecId": codec_id,
        "codecLabel": codec_label,
        "captureBufferMs": state.capture_buffer_ms,
        "bufferMode": initial_mode.as_wire_str(),
        "lockBufferMode": lock_buffer_mode,
        "volumePct": volume_pct,
        "muted": muted,
        "noncePrefix": nonce_prefix_b64,
        "streamId": stream_id,
        "clientId": client_id,
        "sessionKey": session_key_b64,
    });
    if sender
        .send(Message::Text(hello.to_string().into()))
        .await
        .is_err()
    {
        sub_counter.fetch_sub(1, Ordering::Relaxed);
        state.active_clients.fetch_sub(1, Ordering::SeqCst);
        state
            .pairing
            .lock()
            .unwrap()
            .mark_disconnected(&client_id, generation, "hello_send_failed");
        return;
    }

    let send_queue = Arc::new(Mutex::new(ClientSendQueue::new(initial_mode)));
    let send_notify = Arc::new(Notify::new());
    let (writer_err_tx, mut writer_err_rx) = oneshot::channel::<()>();

    let writer_queue = send_queue.clone();
    let writer_notify = send_notify.clone();
    let writer_metrics = state.metrics.clone();
    let writer_handle = tokio::spawn(async move {
        loop {
            writer_notify.notified().await;
            loop {
                let next_msg = {
                    let mut q = writer_queue.lock().unwrap();
                    if q.closed {
                        return;
                    }
                    q.pop_next()
                };
                let Some(msg) = next_msg else {
                    break;
                };
                let is_audio = matches!(msg, Message::Binary(_));
                let t0 = Instant::now();
                let res = sender.send(msg).await;
                if is_audio {
                    let elapsed_us = t0.elapsed().as_micros() as u64;
                    writer_metrics.send_count.fetch_add(1, Ordering::Relaxed);
                    writer_metrics.send_total_us.fetch_add(elapsed_us, Ordering::Relaxed);
                    writer_metrics.send_max_us.fetch_max(elapsed_us, Ordering::Relaxed);
                }
                if res.is_err() {
                    let _ = writer_err_tx.send(());
                    return;
                }
            }
        }
    });

    let ping_epoch = Instant::now();
    let mut ping_interval = tokio::time::interval(WS_PING_INTERVAL);
    ping_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // `interval` yields an immediate first tick; consume it so the first ping/heartbeat
    // is sent after a full period instead of racing the first audio frames.
    ping_interval.tick().await;
    let mut last_pong = Instant::now();
    let mut smoothed_rtt_ms: Option<f32> = None;
    let mut last_resync_at = Instant::now() - Duration::from_secs(5);
    let mut lag_accum: u64 = 0;
    let mut last_stats_counter: u64 = 0;
    let mut sim_hold_buf: Vec<Bytes> = Vec::new();
    let mut sim_frame_tick: u64 = 0;
    let disconnect_reason;
    let mut was_replaced = false;

    loop {
        tokio::select! {
            _ = &mut writer_err_rx => {
                disconnect_reason = "send_error";
                break;
            }
            res = rx.recv() => {
                match res {
                    Ok(frame) => {
                        // Developer-only TCP-like stall/jitter/loss simulator (disabled when 0).
                        if state.sim.loss_pct > 0 && rand::thread_rng().gen_range(0..100) < state.sim.loss_pct {
                            continue;
                        }
                        if state.sim.jitter_ms > 0 {
                            let d = rand::thread_rng().gen_range(0..=state.sim.jitter_ms);
                            if d > 0 {
                                tokio::time::sleep(Duration::from_millis(d)).await;
                            }
                        }
                        if state.sim.stall_ms > 0 {
                            sim_frame_tick += 1;
                            let hold_frames = (state.sim.stall_ms.max(200) / 20).max(10);
                            if sim_frame_tick % 180 < hold_frames && sim_frame_tick > 50 {
                                sim_hold_buf.push(frame);
                                continue;
                            } else if !sim_hold_buf.is_empty() {
                                let mut q = send_queue.lock().unwrap();
                                for held in sim_hold_buf.drain(..) {
                                    q.push_audio(held);
                                }
                                send_notify.notify_one();
                            }
                        }

                        let (dropped, max_frames) = {
                            let mut q = send_queue.lock().unwrap();
                            (q.push_audio(frame), q.max_frames())
                        };
                        if dropped > 0 {
                            state.metrics.lagged_events.fetch_add(1, Ordering::Relaxed);
                            state.metrics.frames_skipped.fetch_add(dropped as u64, Ordering::Relaxed);
                            lag_accum += dropped as u64;
                            if last_resync_at.elapsed() >= Duration::from_secs(1) {
                                debug!(
                                    code = "WS_QUEUE_DROP",
                                    client_id = %client_id,
                                    dropped = lag_accum,
                                    max_frames,
                                    "Per-client queue exceeded limit; dropped oldest frames and sending resync"
                                );
                                lag_accum = 0;
                                last_resync_at = Instant::now();
                                let resync_pkt = {
                                    let mut sc = state.session_crypto.lock().unwrap();
                                    sc.encrypt_heartbeat_frame(1).ok()
                                };
                                if let Some(pkt) = resync_pkt {
                                    send_queue.lock().unwrap().push_resync(pkt);
                                }
                            }
                        }
                        send_notify.notify_one();
                    }
                    Err(broadcast::error::RecvError::Lagged(skipped)) => {
                        state.metrics.lagged_events.fetch_add(1, Ordering::Relaxed);
                        state.metrics.frames_skipped.fetch_add(skipped, Ordering::Relaxed);
                        lag_accum += skipped;
                        if last_resync_at.elapsed() >= Duration::from_secs(1) {
                            debug!(
                                code = "WS_LAGGED",
                                client_id = %client_id,
                                skipped = lag_accum,
                                "Client lagged; sending resync"
                            );
                            lag_accum = 0;
                            last_resync_at = Instant::now();
                            let resync_pkt = {
                                let mut sc = state.session_crypto.lock().unwrap();
                                sc.encrypt_heartbeat_frame(1).ok()
                            };
                            if let Some(pkt) = resync_pkt {
                                send_queue.lock().unwrap().push_resync(pkt);
                                send_notify.notify_one();
                            }
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => {
                        disconnect_reason = "broadcast_closed";
                        break;
                    }
                }
            }
            _ = ping_interval.tick() => {
                if last_pong.elapsed() > WS_DEAD_TIMEOUT {
                    disconnect_reason = "ping_timeout";
                    break;
                }
                let ts_us = ping_epoch.elapsed().as_micros() as u64;
                let q_len = {
                    let mut q = send_queue.lock().unwrap();
                    let len = q.audio_len();
                    q.push_ctrl(Message::Ping(Bytes::copy_from_slice(&ts_us.to_be_bytes())));
                    if let Some(rtt) = smoothed_rtt_ms {
                        if let Ok(hb) = state.session_crypto.lock().unwrap().encrypt_heartbeat_with_rtt(rtt.round().clamp(0.0, u16::MAX as f32) as u16) {
                            q.push_resync(hb);
                        }
                    }
                    len
                };
                send_notify.notify_one();
                state.pairing.lock().unwrap().update_client_runtime(
                    &client_id,
                    None,
                    None,
                    smoothed_rtt_ms,
                    Some(q_len),
                );
            }
            incoming = receiver.next() => {
                match incoming {
                    Some(Ok(Message::Pong(payload))) => {
                        last_pong = Instant::now();
                        if payload.len() == 8 {
                            let mut buf = [0u8; 8];
                            buf.copy_from_slice(&payload);
                            let sent_us = u64::from_be_bytes(buf);
                            let now_us = ping_epoch.elapsed().as_micros() as u64;
                            let sample_ms = now_us.saturating_sub(sent_us) as f32 / 1000.0;
                            smoothed_rtt_ms = Some(match smoothed_rtt_ms {
                                Some(prev) => prev * 0.7 + sample_ms * 0.3,
                                None => sample_ms,
                            });
                        }
                    }
                    Some(Ok(Message::Close(_))) => {
                        disconnect_reason = "client_close";
                        break;
                    }
                    Some(Ok(Message::Binary(bin))) => {
                        last_pong = Instant::now();
                        let key = state.pairing.lock().unwrap().session_key();
                        if let Ok(dec) = decrypt_and_verify(&key, &stats_prefix, &mut last_stats_counter, &bin) {
                            if dec.msg_type == MSG_CLIENT_STATS {
                                if let Ok(report) = serde_json::from_slice::<ClientStatsReport>(&dec.payload) {
                                    state.metrics.last_client_buffer_ms.store(report.buffer_ms as u32, Ordering::Relaxed);
                                    state.metrics.last_client_p95_gap_x10.store((report.p95_gap_ms * 10.0) as u32, Ordering::Relaxed);
                                    state.metrics.last_client_max_gap_x10.store((report.max_gap_ms * 10.0) as u32, Ordering::Relaxed);
                                    state.metrics.last_client_underruns.store(report.underruns, Ordering::Relaxed);
                                }
                            } else if dec.msg_type == MSG_CLIENT_MODE {
                                if let Ok(upd) = serde_json::from_slice::<ClientModeUpdate>(&dec.payload) {
                                    if state.lock_mode.load(Ordering::Relaxed) {
                                        debug!(
                                            code = "WS_MODE_LOCKED",
                                            client_id = %client_id,
                                            requested = %upd.mode,
                                            "Ignored client buffer mode change (locked by PC)"
                                        );
                                    } else if let Some(new_mode) = JitterMode::from_wire_str(&upd.mode) {
                                        let trimmed = send_queue.lock().unwrap().set_mode(new_mode);
                                        state.pairing.lock().unwrap().update_client_runtime(
                                            &client_id,
                                            Some(new_mode.as_wire_str()),
                                            None,
                                            None,
                                            None,
                                        );
                                        info!(
                                            code = "WS_MODE_CHANGED",
                                            client_id = %client_id,
                                            mode = new_mode.as_wire_str(),
                                            queue_limit_ms = new_mode.queue_limit_ms(),
                                            trimmed,
                                            "Client updated buffer mode"
                                        );
                                    }
                                }
                            }
                        } else {
                            debug!(code = "WS_UNAUTH_BINARY_REJECTED", client_id = %client_id, "Rejected unauthenticated or invalid binary client message");
                        }
                    }
                    Some(Ok(Message::Text(_))) => {
                        last_pong = Instant::now();
                        debug!(code = "WS_UNAUTH_TEXT_REJECTED", client_id = %client_id, "Ignored unauthenticated text message from client");
                    }
                    Some(Ok(_)) => {
                        last_pong = Instant::now();
                    }
                    Some(Err(_)) | None => {
                        disconnect_reason = "recv_eof";
                        break;
                    }
                }
            }
            changed = kick_rx.changed() => {
                if changed.is_ok() && *kick_rx.borrow() != initial_kick {
                    {
                        let mut q = send_queue.lock().unwrap();
                        q.push_ctrl(Message::Text(r#"{"type":"kicked"}"#.into()));
                        q.push_ctrl(Message::Close(None));
                    }
                    send_notify.notify_one();
                    disconnect_reason = "kicked";
                    break;
                }
            }
            res = control_rx.recv() => {
                match res {
                    Ok(control) => {
                        match control {
                            ServerControl::Volume { pct, muted } => {
                                let payload = serde_json::json!({
                                    "type": "volume",
                                    "pct": pct,
                                    "muted": muted,
                                })
                                .to_string();
                                send_queue
                                    .lock()
                                    .unwrap()
                                    .push_ctrl(Message::Text(payload.into()));
                                send_notify.notify_one();
                            }
                            ServerControl::Mode { mode, lock } => {
                                if let Some(new_mode) = mode {
                                    let trimmed = send_queue.lock().unwrap().set_mode(new_mode);
                                    state.pairing.lock().unwrap().update_client_runtime(
                                        &client_id,
                                        Some(new_mode.as_wire_str()),
                                        None,
                                        None,
                                        None,
                                    );
                                    debug!(
                                        code = "WS_MODE_FORCED",
                                        client_id = %client_id,
                                        mode = new_mode.as_wire_str(),
                                        trimmed,
                                        "PC applied buffer mode"
                                    );
                                }
                                let payload = serde_json::json!({
                                    "type": "mode",
                                    "mode": mode.map(|m| m.as_wire_str()),
                                    "lock": lock,
                                })
                                .to_string();
                                send_queue
                                    .lock()
                                    .unwrap()
                                    .push_ctrl(Message::Text(payload.into()));
                                send_notify.notify_one();
                            }
                            ServerControl::Disconnect { target, hold_secs } => {
                                if target.as_deref().is_none_or(|t| t == client_id) {
                                    let payload = serde_json::json!({
                                        "type": "disconnect",
                                        "holdSecs": hold_secs,
                                    })
                                    .to_string();
                                    {
                                        let mut q = send_queue.lock().unwrap();
                                        q.push_ctrl(Message::Text(payload.into()));
                                        q.push_ctrl(Message::Close(None));
                                    }
                                    send_notify.notify_one();
                                    disconnect_reason = "disconnected_by_pc";
                                    break;
                                }
                            }
                            ServerControl::Reconnect { target } => {
                                if target.as_deref().is_none_or(|t| t == client_id) {
                                    {
                                        let mut q = send_queue.lock().unwrap();
                                        q.push_ctrl(Message::Text(r#"{"type":"reconnect"}"#.into()));
                                        q.push_ctrl(Message::Close(None));
                                    }
                                    send_notify.notify_one();
                                    disconnect_reason = "codec_reconnect";
                                    break;
                                }
                            }
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(broadcast::error::RecvError::Closed) => {}
                }
            }
            changed = replace_rx.changed() => {                if changed.is_ok() {
                    let val = *replace_rx.borrow();
                    if val == REVOKED_GENERATION {
                        {
                            let mut q = send_queue.lock().unwrap();
                            q.push_ctrl(Message::Text(r#"{"type":"kicked"}"#.into()));
                            q.push_ctrl(Message::Close(None));
                        }
                        send_notify.notify_one();
                        disconnect_reason = "revoked";
                        break;
                    } else if val > generation {
                        was_replaced = true;
                        disconnect_reason = "replaced";
                        {
                            let mut q = send_queue.lock().unwrap();
                            q.push_ctrl(Message::Close(None));
                        }
                        send_notify.notify_one();
                        break;
                    }
                }
            }
        }
    }

    // Allow final queued close/kick message to flush briefly, then stop writer.
    tokio::time::sleep(Duration::from_millis(10)).await;
    {
        let mut q = send_queue.lock().unwrap();
        q.closed = true;
    }
    send_notify.notify_one();
    let _ = writer_handle.await;

    sub_counter.fetch_sub(1, Ordering::Relaxed);
    if !was_replaced {
        state.active_clients.fetch_sub(1, Ordering::SeqCst);
        state
            .pairing
            .lock()
            .unwrap()
            .mark_disconnected(&client_id, generation, disconnect_reason);
    }
    info!(code = "WS_SOCKET_EXIT", ip = %peer.ip(), client_id = %client_id, reason = disconnect_reason, "Socket closed");
}
