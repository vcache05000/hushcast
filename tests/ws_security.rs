use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use hushcast::audio::jitter::JitterMode;
use hushcast::audio::pacer::{spawn_paced_pipeline_with_telemetry, PacerTelemetry};
use hushcast::auth::pairing::PairingManager;
use hushcast::capture::{BufferPool, CapturedAudio};
use hushcast::crypto::e2e::{
    decrypt_and_verify, SessionCrypto, CODEC_OPUS, CODEC_PCM16, HEADER_LEN, MSG_AUDIO,
    MSG_CLIENT_MODE, MSG_HEARTBEAT,
};
use hushcast::server::ws::ClientSendQueue;
use hushcast::server::{build_router, ServerControl, ServerMetrics, ServerState, SimConfig};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::net::TcpListener;
use tokio::sync::{broadcast, mpsc};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::Message;

fn pair_test_device(pairing: &Arc<Mutex<PairingManager>>) -> String {
    let mut p = pairing.lock().unwrap();
    let pin = p.open_pairing();
    let creds = p
        .pair_with_pin(IpAddr::V4(Ipv4Addr::LOCALHOST), &pin, "Test iPhone")
        .unwrap();
    format!("resume.{}.{}", creds.client_id, creds.device_token)
}

async fn spawn_test_server(
    _grace: Duration,
    max_clients: usize,
) -> (
    SocketAddr,
    Arc<Mutex<PairingManager>>,
    Arc<Mutex<SessionCrypto>>,
    [u8; 32],
    [u8; 4],
    broadcast::Sender<Bytes>,
    broadcast::Sender<Bytes>,
    Arc<AtomicUsize>,
    Arc<AtomicUsize>,
    Arc<Mutex<[u8; 4]>>,
    ServerState,
) {
    let (pairing_mgr, kick_rx) = PairingManager::new();
    let key = pairing_mgr.session_key();
    let sc = SessionCrypto::from_key(key);
    let prefix = sc.nonce_prefix();

    let (opus_tx, _) = broadcast::channel(8);
    let (pcm_tx, _) = broadcast::channel(8);
    let opus_subs = Arc::new(AtomicUsize::new(0));
    let pcm_subs = Arc::new(AtomicUsize::new(0));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let origin = format!("https://{addr}");
    let pairing = Arc::new(Mutex::new(pairing_mgr));
    let session_crypto = Arc::new(Mutex::new(sc));
    let nonce_prefix = Arc::new(Mutex::new(prefix));
    let state = ServerState {
        opus_tx: opus_tx.clone(),
        pcm_tx: pcm_tx.clone(),
        opus_subs: opus_subs.clone(),
        pcm_subs: pcm_subs.clone(),
        preferred_codec: Arc::new(AtomicU8::new(1)),
        active_clients: Arc::new(AtomicUsize::new(0)),
        max_clients,
        pairing: pairing.clone(),
        session_crypto: session_crypto.clone(),
        force_rekey: Arc::new(AtomicBool::new(false)),
        kick_rx,
        nonce_prefix: nonce_prefix.clone(),
        allowed_origins: Arc::new(vec![origin]),
        notify_on_connect: false,
        capture_buffer_ms: 30,
        metrics: Arc::new(ServerMetrics::default()),
        sim: SimConfig::default(),
        control_tx: broadcast::channel(16).0,
        volume_pct: Arc::new(AtomicU8::new(100)),
        muted: Arc::new(AtomicBool::new(false)),
        default_mode: Arc::new(Mutex::new(None)),
        lock_mode: Arc::new(AtomicBool::new(false)),
    };

    let app = build_router(state.clone());
    tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    });

    (
        addr,
        pairing,
        session_crypto,
        key,
        prefix,
        opus_tx,
        pcm_tx,
        opus_subs,
        pcm_subs,
        nonce_prefix,
        state,
    )
}

#[tokio::test]
async fn ws_security_codec_selection_grace_replace_and_lag_resync() {
    let (addr, pairing, session_crypto, key, prefix, opus_tx, _pcm_tx, _os, _ps, _np, _state) =
        spawn_test_server(Duration::from_secs(60), 1).await;
    let origin = format!("https://{addr}");
    let ws_url = format!("ws://{addr}/ws");

    // 1. Wrong Origin -> rejected
    let mut req_bad_origin = ws_url.clone().into_client_request().unwrap();
    req_bad_origin
        .headers_mut()
        .insert("Origin", HeaderValue::from_static("https://evil.example"));
    req_bad_origin.headers_mut().insert(
        "Sec-WebSocket-Protocol",
        HeaderValue::from_static("hushcast-v1, codecs.opus-pcm, token.invalid"),
    );
    assert!(tokio_tungstenite::connect_async(req_bad_origin).await.is_err());

    // 2. Wrong Token -> rejected
    let mut req_bad_token = ws_url.clone().into_client_request().unwrap();
    req_bad_token
        .headers_mut()
        .insert("Origin", HeaderValue::from_str(&origin).unwrap());
    req_bad_token.headers_mut().insert(
        "Sec-WebSocket-Protocol",
        HeaderValue::from_static("hushcast-v1, codecs.opus-pcm, token.wrong-token"),
    );
    assert!(tokio_tungstenite::connect_async(req_bad_token).await.is_err());

    // 3. Valid paired credential + codecs.pcm -> server picks PCM (1) for this connection
    let cred = pair_test_device(&pairing);

    let mut req_pcm = ws_url.clone().into_client_request().unwrap();
    req_pcm
        .headers_mut()
        .insert("Origin", HeaderValue::from_str(&origin).unwrap());
    req_pcm.headers_mut().insert(
        "Sec-WebSocket-Protocol",
        HeaderValue::from_str(&format!("hushcast-v1, codecs.pcm, {cred}")).unwrap(),
    );
    let (mut ws_pcm, _) = tokio_tungstenite::connect_async(req_pcm).await.unwrap();
    let hello_pcm: serde_json::Value = serde_json::from_str(
        match ws_pcm.next().await.unwrap().unwrap() {
            Message::Text(t) => t,
            other => panic!("expected hello, got {other:?}"),
        }
        .as_str(),
    )
    .unwrap();
    assert_eq!(hello_pcm["codecId"].as_u64().unwrap(), CODEC_PCM16 as u64);
    drop(ws_pcm);

    // 4. Reconnect with codecs.opus-pcm -> server picks Opus (2) and replaces without hitting max_clients=1
    let mut req_opus = ws_url.clone().into_client_request().unwrap();
    req_opus
        .headers_mut()
        .insert("Origin", HeaderValue::from_str(&origin).unwrap());
    req_opus.headers_mut().insert(
        "Sec-WebSocket-Protocol",
        HeaderValue::from_str(&format!("hushcast-v1, codecs.opus-pcm, {cred}")).unwrap(),
    );
    let (mut ws_opus, _) = tokio_tungstenite::connect_async(req_opus).await.unwrap();
    let hello_opus: serde_json::Value = serde_json::from_str(
        match ws_opus.next().await.unwrap().unwrap() {
            Message::Text(t) => t,
            other => panic!("expected hello, got {other:?}"),
        }
        .as_str(),
    )
    .unwrap();
    assert_eq!(hello_opus["codecId"].as_u64().unwrap(), CODEC_OPUS as u64);

    // 5. Verify replay protection & nonce monotonicity
    let pkt1 = session_crypto
        .lock()
        .unwrap()
        .encrypt_audio_frame(CODEC_OPUS, b"audio-payload-1")
        .unwrap();
    opus_tx.send(Bytes::from(pkt1)).unwrap();

    let bin1 = match ws_opus.next().await.unwrap().unwrap() {
        Message::Binary(b) => b,
        other => panic!("expected Binary frame, got {other:?}"),
    };
    let mut last = 0u64;
    let dec1 = decrypt_and_verify(&key, &prefix, &mut last, &bin1).unwrap();
    assert_eq!(dec1.codec_id, CODEC_OPUS);
    assert!(decrypt_and_verify(&key, &prefix, &mut last, &bin1).is_err());

    // 6. Overflow broadcast channel -> Lagged triggers Resync (MSG_HEARTBEAT kind=1)
    for i in 0..16u8 {
        let p = session_crypto
            .lock()
            .unwrap()
            .encrypt_audio_frame(CODEC_OPUS, &[i; 8])
            .unwrap();
        let _ = opus_tx.send(Bytes::from(p));
    }
    let mut saw_resync = false;
    for _ in 0..16 {
        if let Some(Ok(Message::Binary(b))) = ws_opus.next().await {
            if let Ok(d) = decrypt_and_verify(&key, &prefix, &mut last, &b) {
                if d.msg_type == MSG_HEARTBEAT && d.payload.first() == Some(&1) {
                    saw_resync = true;
                    break;
                }
            }
        }
    }
    assert!(saw_resync, "expected Lagged to trigger encrypted Resync control frame");
}

#[tokio::test]
async fn paced_pipeline_emits_steady_20ms_frames_including_silence() {
    let (addr, pairing, session_crypto, key, prefix, opus_tx, pcm_tx, opus_subs, pcm_subs, nonce_prefix, _state) =
        spawn_test_server(Duration::from_secs(60), 2).await;
    let (cap_tx, cap_rx) = mpsc::channel::<CapturedAudio>(8);
    let telemetry = Arc::new(PacerTelemetry::default());

    let handle = spawn_paced_pipeline_with_telemetry(
        cap_rx,
        opus_tx,
        pcm_tx,
        opus_subs,
        pcm_subs,
        session_crypto,
        pairing.clone(),
        nonce_prefix,
        30,
        Arc::new(AtomicBool::new(false)),
        BufferPool::default(),
        telemetry.clone(),
    );

    let cred = pair_test_device(&pairing);
    let origin = format!("https://{addr}");

    let mut req = format!("ws://{addr}/ws").into_client_request().unwrap();
    req.headers_mut()
        .insert("Origin", HeaderValue::from_str(&origin).unwrap());
    req.headers_mut().insert(
        "Sec-WebSocket-Protocol",
        HeaderValue::from_str(&format!("hushcast-v1, codecs.opus-pcm, {cred}")).unwrap(),
    );
    let (mut ws, _) = tokio_tungstenite::connect_async(req).await.unwrap();
    let _hello = ws.next().await.unwrap().unwrap();

    // Send NO audio from cap_tx (synthetic silence) and verify server emits steady ~20ms Opus silence frames.
    let t0 = Instant::now();
    let mut last = 0u64;
    let mut count = 0;
    while count < 5 {
        if let Some(Ok(Message::Binary(b))) = ws.next().await {
            let dec = decrypt_and_verify(&key, &prefix, &mut last, &b).unwrap();
            if dec.msg_type == MSG_AUDIO {
                assert_eq!(dec.codec_id, CODEC_OPUS);
                count += 1;
            }
        }
    }
    let elapsed = t0.elapsed();
    assert!(elapsed >= Duration::from_millis(60), "too fast: {elapsed:?}");
    assert!(elapsed <= Duration::from_millis(300), "too slow: {elapsed:?}");

    // The pacer must record per-stage telemetry while encoding/encrypting.
    use Ordering::Relaxed;
    assert!(telemetry.frames_sent.load(Relaxed) >= 5);
    assert!(telemetry.encode_ops.load(Relaxed) >= 5);
    assert!(telemetry.encode_ns.load(Relaxed) > 0);
    assert!(telemetry.encrypt_ops.load(Relaxed) >= 5);
    assert!(telemetry.encrypt_ns.load(Relaxed) > 0);
    assert!(telemetry.send_ops.load(Relaxed) >= 5);

    drop(cap_tx);
    handle.abort();
}

fn encrypt_client_mode_msg(
    key: &[u8; 32],
    server_prefix: &[u8; 4],
    stream_id: u32,
    counter: u64,
    mode: &str,
) -> Vec<u8> {
    let client_prefix = SessionCrypto::client_stats_prefix(server_prefix);
    let header = SessionCrypto::build_header(MSG_CLIENT_MODE, stream_id, counter, 0x00);
    let nonce = SessionCrypto::build_nonce(&client_prefix, counter);
    let cipher = Aes256Gcm::new_from_slice(key).unwrap();
    let payload = format!(r#"{{"mode":"{mode}"}}"#);
    let ct = cipher
        .encrypt(
            Nonce::from_slice(&nonce),
            Payload {
                msg: payload.as_bytes(),
                aad: &header,
            },
        )
        .unwrap();
    let mut out = Vec::with_capacity(HEADER_LEN + ct.len());
    out.extend_from_slice(&header);
    out.extend_from_slice(&ct);
    out
}

#[tokio::test]
async fn min_40_queue_limit_drops_oldest_and_sends_max_one_resync_per_second() {
    // 1. Unit check on ClientSendQueue for Minimum 40 (100 ms = 5 frames max)
    let mut q = ClientSendQueue::new(JitterMode::Min40);
    assert_eq!(q.max_frames(), 5);
    let mut total_dropped = 0;
    for i in 0..12u8 {
        total_dropped += q.push_audio(Bytes::from(vec![i]));
    }
    assert_eq!(q.audio_len(), 5);
    assert_eq!(total_dropped, 7);
    let mut kept = Vec::new();
    while let Some(axum::extract::ws::Message::Binary(b)) = q.pop_next() {
        kept.push(b[0]);
    }
    assert_eq!(kept, vec![7, 8, 9, 10, 11]);

    // 2. Loopback WebSocket check: client declares mode.min_40, stops reading while 12 frames arrive.
    let (addr, pairing, session_crypto, key, prefix, opus_tx, _pcm_tx, _os, _ps, _np, _state) =
        spawn_test_server(Duration::from_secs(60), 2).await;
    let cred = pair_test_device(&pairing);
    let origin = format!("https://{addr}");

    let mut req = format!("ws://{addr}/ws").into_client_request().unwrap();
    req.headers_mut()
        .insert("Origin", HeaderValue::from_str(&origin).unwrap());
    req.headers_mut().insert(
        "Sec-WebSocket-Protocol",
        HeaderValue::from_str(&format!("hushcast-v1, codecs.opus-pcm, mode.min_40, {cred}")).unwrap(),
    );
    let (mut ws, _) = tokio_tungstenite::connect_async(req).await.unwrap();
    let hello: serde_json::Value = serde_json::from_str(
        match ws.next().await.unwrap().unwrap() {
            Message::Text(t) => t,
            other => panic!("expected hello, got {other:?}"),
        }
        .as_str(),
    )
    .unwrap();
    assert_eq!(hello["bufferMode"].as_str().unwrap(), "min_40");
    assert_eq!(hello["captureBufferMs"].as_u64().unwrap(), 30);

    // Client stops reading while 12 frames are pushed (exceeds 8-slot broadcast & 5-slot min_40 queue).
    for i in 0..12u8 {
        let pkt = session_crypto
            .lock()
            .unwrap()
            .encrypt_audio_frame(CODEC_OPUS, &[i; 8])
            .unwrap();
        let _ = opus_tx.send(Bytes::from(pkt));
    }
    tokio::time::sleep(Duration::from_millis(50)).await;

    let mut resync_count = 0usize;
    let mut audio_payloads = Vec::new();
    let mut last = 0u64;
    for _ in 0..20 {
        match tokio::time::timeout(Duration::from_millis(100), ws.next()).await {
            Ok(Some(Ok(Message::Binary(b)))) => {
                if let Ok(dec) = decrypt_and_verify(&key, &prefix, &mut last, &b) {
                    if dec.msg_type == MSG_HEARTBEAT && dec.payload.first() == Some(&1) {
                        resync_count += 1;
                    } else if dec.msg_type == MSG_AUDIO {
                        audio_payloads.push(dec.payload[0]);
                    }
                }
            }
            _ => break,
        }
    }
    assert!(resync_count <= 1, "expected at most 1 resync per second, got {resync_count}");
    assert!(!audio_payloads.is_empty(), "expected newer audio frames");
    assert!(audio_payloads.len() <= 8, "expected bounded audio frames, got {}", audio_payloads.len());
}

#[tokio::test]
async fn authenticated_mode_change_updates_queue_not_codec_and_unauth_rejected() {
    let (addr, pairing, session_crypto, key, prefix, opus_tx, _pcm_tx, _os, _ps, _np, _state) =
        spawn_test_server(Duration::from_secs(60), 2).await;
    let cred = pair_test_device(&pairing);
    let origin = format!("https://{addr}");

    // Unauthenticated mode change / connection without valid token is rejected.
    let mut unauth_req = format!("ws://{addr}/ws").into_client_request().unwrap();
    unauth_req
        .headers_mut()
        .insert("Origin", HeaderValue::from_str(&origin).unwrap());
    unauth_req.headers_mut().insert(
        "Sec-WebSocket-Protocol",
        HeaderValue::from_static("hushcast-v1, codecs.opus-pcm, mode.min_40, resume.invalid.secret"),
    );
    assert!(tokio_tungstenite::connect_async(unauth_req).await.is_err());

    // Connect authenticated in Stable mode with Opus
    let mut req = format!("ws://{addr}/ws").into_client_request().unwrap();
    req.headers_mut()
        .insert("Origin", HeaderValue::from_str(&origin).unwrap());
    req.headers_mut().insert(
        "Sec-WebSocket-Protocol",
        HeaderValue::from_str(&format!("hushcast-v1, codecs.opus-pcm, mode.stable, {cred}")).unwrap(),
    );
    let (mut ws, _) = tokio_tungstenite::connect_async(req).await.unwrap();
    let hello: serde_json::Value = serde_json::from_str(
        match ws.next().await.unwrap().unwrap() {
            Message::Text(t) => t,
            other => panic!("expected hello, got {other:?}"),
        }
        .as_str(),
    )
    .unwrap();
    assert_eq!(hello["codecId"].as_u64().unwrap(), CODEC_OPUS as u64);
    assert_eq!(hello["bufferMode"].as_str().unwrap(), "stable");
    let stream_id = hello["streamId"].as_u64().unwrap() as u32;

    // Send an unauthenticated plaintext mode change + tampered binary mode change (must be ignored/rejected).
    ws.send(Message::Text(r#"{"type":"mode","mode":"min_40"}"#.into()))
        .await
        .unwrap();
    let mut bad_bin = encrypt_client_mode_msg(&key, &prefix, stream_id, 1, "min_40");
    let last_idx = bad_bin.len() - 1;
    bad_bin[last_idx] ^= 0xff;
    ws.send(Message::Binary(bad_bin.into())).await.unwrap();

    // Send valid authenticated encrypted mode change to min_40
    let good_bin = encrypt_client_mode_msg(&key, &prefix, stream_id, 2, "min_40");
    ws.send(Message::Binary(good_bin.into())).await.unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;

    // Verify codec is still Opus (never reset or changed)
    let pkt = session_crypto
        .lock()
        .unwrap()
        .encrypt_audio_frame(CODEC_OPUS, b"after-mode-change")
        .unwrap();
    opus_tx.send(Bytes::from(pkt)).unwrap();

    let mut last = 0u64;
    let mut got_opus = false;
    for _ in 0..5 {
        if let Some(Ok(Message::Binary(b))) = ws.next().await {
            if let Ok(dec) = decrypt_and_verify(&key, &prefix, &mut last, &b) {
                if dec.msg_type == MSG_AUDIO {
                    assert_eq!(dec.codec_id, CODEC_OPUS);
                    got_opus = true;
                    break;
                }
            }
        }
    }
    assert!(got_opus, "expected Opus audio frame after authenticated mode change");
}

#[tokio::test]
async fn pc_controls_push_defaults_and_live_volume_to_phone() {
    let (addr, pairing, _sc, _key, _prefix, _opus, _pcm, _os, _ps, _np, state) =
        spawn_test_server(Duration::from_secs(60), 2).await;

    // PC-side defaults chosen before the phone connects.
    *state.default_mode.lock().unwrap() = Some(JitterMode::Low150);
    state.lock_mode.store(true, Ordering::Relaxed);
    state.volume_pct.store(35, Ordering::Relaxed);
    state.muted.store(true, Ordering::Relaxed);

    let cred = pair_test_device(&pairing);
    let origin = format!("https://{addr}");
    let mut req = format!("ws://{addr}/ws").into_client_request().unwrap();
    req.headers_mut()
        .insert("Origin", HeaderValue::from_str(&origin).unwrap());
    req.headers_mut().insert(
        "Sec-WebSocket-Protocol",
        HeaderValue::from_str(&format!("hushcast-v1, codecs.opus-pcm, mode.stable, {cred}")).unwrap(),
    );
    let (mut ws, _) = tokio_tungstenite::connect_async(req).await.unwrap();

    let hello: serde_json::Value = serde_json::from_str(
        match ws.next().await.unwrap().unwrap() {
            Message::Text(t) => t,
            other => panic!("expected hello, got {other:?}"),
        }
        .as_str(),
    )
    .unwrap();

    // The PC default overrides the phone's requested `stable` mode.
    assert_eq!(hello["bufferMode"].as_str().unwrap(), "low_150");
    assert_eq!(hello["volumePct"].as_u64().unwrap(), 35);
    assert!(hello["muted"].as_bool().unwrap());
    assert!(hello["lockBufferMode"].as_bool().unwrap());

    // Live PC volume change is pushed to the phone as a JSON control frame.
    state
        .control_tx
        .send(ServerControl::Volume {
            pct: 80,
            muted: false,
        })
        .unwrap();

    let volume_msg = loop {
        match tokio::time::timeout(Duration::from_secs(2), ws.next()).await {
            Ok(Some(Ok(Message::Text(t)))) => break t,
            Ok(Some(Ok(_))) => continue,
            other => panic!("expected a text control frame, got {other:?}"),
        }
    };
    let volume: serde_json::Value = serde_json::from_str(volume_msg.as_str()).unwrap();
    assert_eq!(volume["type"].as_str().unwrap(), "volume");
    assert_eq!(volume["pct"].as_u64().unwrap(), 80);
    assert!(!volume["muted"].as_bool().unwrap());
}
