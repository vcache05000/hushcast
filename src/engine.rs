use crate::audio::jitter::JitterMode;
use crate::audio::pacer::{spawn_paced_pipeline_with_telemetry, PacerTelemetry};
use crate::auth::pairing::{DeviceSummary, PairingManager, PairingUiState};
use crate::capture::{self, AudioDeviceInfo, BufferPool, CaptureHandle, CapturedAudio};
use crate::config::{AppConfig, CodecKind};
use crate::crypto;
use crate::crypto::e2e::SessionCrypto;
use crate::mdns::{MdnsAdvertiser, MDNS_HOSTNAME};
use crate::server::{self, ServerControl, ServerMetrics, ServerState, SimConfig};
use anyhow::Result;
use bytes::Bytes;
use rand::RngCore;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tracing::{debug, error, info, warn};

/// High-level streaming status shown in the header and tray.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EngineStatus {
    Stopped,
    Starting,
    Running,
    Streaming(usize),
    Error { code: String, message: String },
}

/// Commands sent from the UI/CLI shell to `HushcastEngine`.
#[derive(Debug, Clone)]
pub enum EngineCommand {
    StartStreaming(AppConfig),
    StopStreaming,
    OpenPairing,
    ClosePairing,
    RevokeDevice(String),
    RevokeAll,
    SetDevice(Option<String>),
    SetPreferredCodec(CodecKind),
    ApplyCodecNow,
    SetVolume(u8),
    SetMuted(bool),
    SetDefaultBufferMode(Option<JitterMode>),
    SetLockBufferMode(bool),
    ApplyBufferMode(JitterMode),
    DisconnectDevice(String),
    DisconnectAll,
    StartCaSetup(u16),
    StopCaSetup,
    RefreshDevices,
    Shutdown,
}

/// Live snapshot of engine state observed by the UI/CLI shell at up to 10 Hz.
#[derive(Debug, Clone)]
pub struct EngineSnapshot {
    pub status: EngineStatus,
    /// Primary URL advertised over mDNS (`https://hushcast.local:<port>/`).
    pub server_url: String,
    /// Direct-IP fallback for networks where mDNS is blocked.
    pub server_url_ip: String,
    /// Whether the mDNS name is registered and should be used for the QR code.
    pub mdns_active: bool,
    pub active_device_name: String,
    pub available_devices: Arc<Vec<AudioDeviceInfo>>,
    pub active_clients: usize,
    pub max_clients: usize,
    pub preferred_codec: CodecKind,
    pub pairing_pin: Option<(String, u64)>,
    pub pairing_ui: PairingUiState,
    pub devices: Arc<Vec<DeviceSummary>>,
    pub ca_fingerprint_sha256: String,
    pub mobileconfig_path: PathBuf,
    pub ca_setup_url: Option<String>,
    pub silence_secs: f32,
    /// Buffer mode reported by the first connected phone (kept in sync with the PC UI).
    pub client_buffer_mode: Option<JitterMode>,
    pub capture_running: bool,
    pub last_error: Option<String>,
}

struct ActiveStream {
    cap_handle: Option<Box<dyn CaptureHandle>>,
    cap_tx: mpsc::Sender<CapturedAudio>,
    cap_pool: BufferPool,
    pacer_handle: JoinHandle<()>,
    https_handle: axum_server::Handle,
    telemetry: Arc<PacerTelemetry>,
    metrics: Arc<ServerMetrics>,
    preferred_codec: Arc<AtomicU8>,
    force_rekey: Arc<AtomicBool>,
    session_crypto: Arc<Mutex<SessionCrypto>>,
    nonce_prefix: Arc<Mutex<[u8; 4]>>,
    active_clients: Arc<AtomicUsize>,
    max_clients: usize,
    server: ServerState,
    mdns: Option<MdnsAdvertiser>,
}

/// Controllable Hushcast streaming, pairing, and server engine.
pub struct HushcastEngine {
    cmd_tx: mpsc::UnboundedSender<EngineCommand>,
    snapshot_rx: watch::Receiver<Arc<EngineSnapshot>>,
}

impl HushcastEngine {
    /// Initialize the engine. Starts streaming immediately if `cfg.auto_start_streaming` is true.
    /// Must be called from within a Tokio runtime.
    pub fn start(cfg: AppConfig) -> Result<Self> {
        let tls = crypto::certs::ensure_tls_material(&cfg.config_dir, cfg.bind_ip, &cfg.hostname)?;
        let trusted_devices_path = cfg.config_dir.join("trusted_devices.json");
        let (pairing_mgr, kick_rx) = PairingManager::new_with_store(Some(trusted_devices_path));
        let pairing = Arc::new(Mutex::new(pairing_mgr));

        let backend = capture::default_backend();
        let available_devices = backend.list_output_devices().unwrap_or_default();
        let (server_url, server_url_ip) = urls_for(&cfg);

        let mut initial_snapshot = {
            let p = pairing.lock().unwrap();
            EngineSnapshot {
                status: EngineStatus::Stopped,
                server_url,
                server_url_ip,
                mdns_active: false,
                active_device_name: "Default".to_string(),
                available_devices: Arc::new(available_devices),
                active_clients: 0,
                max_clients: cfg.max_clients,
                preferred_codec: cfg.codec,
                pairing_pin: p.active_pin(),
                pairing_ui: p.pairing_ui_state(),
                devices: Arc::new(p.list_devices()),
                ca_fingerprint_sha256: tls.ca_fingerprint_sha256.clone(),
                mobileconfig_path: tls.mobileconfig_path.clone(),
                ca_setup_url: None,
                silence_secs: 0.0,
                client_buffer_mode: None,
                capture_running: false,
                last_error: None,
            }
        };

        let mut active_stream: Option<ActiveStream> = None;
        if cfg.auto_start_streaming {
            match start_stream_runtime(&cfg, &tls, &pairing, &kick_rx) {
                Ok((stream, dev_name)) => {
                    initial_snapshot.active_device_name = dev_name;
                    initial_snapshot.status = EngineStatus::Running;
                    initial_snapshot.capture_running = true;
                    initial_snapshot.mdns_active = stream.mdns.is_some();
                    active_stream = Some(stream);
                }
                Err((code, msg)) => {
                    initial_snapshot.status = EngineStatus::Error {
                        code: code.clone(),
                        message: msg.clone(),
                    };
                    initial_snapshot.last_error = Some(msg);
                }
            }
        }

        let mut ca_shutdown_tx: Option<oneshot::Sender<()>> = if let Some(ca_port) = cfg.ca_port {
            let (tx, rx) = oneshot::channel();
            let ca_addr = SocketAddr::new(cfg.bind_ip, ca_port);
            let tls_ca = tls.clone();
            let ca_ip = advertised_ip(&cfg);
            initial_snapshot.ca_setup_url = Some(format!("http://{ca_ip}:{ca_port}/"));
            tokio::spawn(async move {
                if let Err(e) =
                    server::ca_http::run_ca_http_server_with_shutdown(ca_addr, &tls_ca, rx).await
                {
                    error!(error = %e, "CA HTTP server error");
                }
            });
            Some(tx)
        } else {
            None
        };

        let (snapshot_tx, snapshot_rx) = watch::channel(Arc::new(initial_snapshot.clone()));
        let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel();

        tokio::spawn(async move {
            let mut snap = initial_snapshot;
            let mut stream_opt = active_stream;
            let mut current_cfg = cfg;
            let mut tls_mat = tls;
            let mut refresh_iv = tokio::time::interval(Duration::from_millis(100));
            let mut tick_count: u32 = 0;
            let mut silence_since: Option<Instant> = None;

            loop {
                tokio::select! {
                    maybe_cmd = cmd_rx.recv() => {
                        let Some(cmd) = maybe_cmd else { break; };
                        match cmd {
                            EngineCommand::StartStreaming(new_cfg) => {
                                stop_stream_runtime(&mut stream_opt, &mut ca_shutdown_tx, &mut snap);
                                current_cfg = new_cfg;
                                if let Ok(new_tls) = crypto::certs::ensure_tls_material(&current_cfg.config_dir, current_cfg.bind_ip, &current_cfg.hostname) {
                                    tls_mat = new_tls;
                                    snap.ca_fingerprint_sha256 = tls_mat.ca_fingerprint_sha256.clone();
                                    snap.mobileconfig_path = tls_mat.mobileconfig_path.clone();
                                }
                                let (mdns_url, ip_url) = urls_for(&current_cfg);
                                snap.server_url = mdns_url;
                                snap.server_url_ip = ip_url;
                                snap.max_clients = current_cfg.max_clients;
                                snap.preferred_codec = current_cfg.codec;
                                snap.status = EngineStatus::Starting;
                                let _ = snapshot_tx.send(Arc::new(snap.clone()));

                                match start_stream_runtime(&current_cfg, &tls_mat, &pairing, &kick_rx) {
                                    Ok((stream, dev_name)) => {
                                        snap.active_device_name = dev_name;
                                        snap.status = EngineStatus::Running;
                                        snap.capture_running = true;
                                        snap.last_error = None;
                                        snap.mdns_active = stream.mdns.is_some();
                                        silence_since = None;
                                        stream_opt = Some(stream);
                                        info!(
                                            device = %snap.active_device_name,
                                            port = current_cfg.port,
                                            codec = ?current_cfg.codec,
                                            "Streaming started"
                                        );
                                    }
                                    Err((code, msg)) => {
                                        warn!(code = %code, error = %msg, "Failed to start streaming");
                                        snap.status = EngineStatus::Error { code, message: msg.clone() };
                                        snap.capture_running = false;
                                        snap.mdns_active = false;
                                        snap.last_error = Some(msg);
                                    }
                                }
                            }
                            EngineCommand::StopStreaming => {
                                stop_stream_runtime(&mut stream_opt, &mut ca_shutdown_tx, &mut snap);
                                silence_since = None;
                                info!("Streaming stopped");
                            }
                            EngineCommand::OpenPairing => {
                                pairing.lock().unwrap().open_pairing();
                                snap.last_error = None;
                            }
                            EngineCommand::ClosePairing => {
                                pairing.lock().unwrap().close_pairing();
                            }
                            EngineCommand::RevokeDevice(sel) => {
                                if pairing.lock().unwrap().revoke_device(&sel).is_some() {
                                    if let Some(s) = stream_opt.as_ref() {
                                        s.force_rekey.store(true, Ordering::SeqCst);
                                    }
                                    snap.last_error = None;
                                } else {
                                    snap.last_error = Some(format!("No matching device for '{sel}'"));
                                }
                            }
                            EngineCommand::RevokeAll => {
                                let new_key = pairing.lock().unwrap().kick_all();
                                if let Some(s) = stream_opt.as_ref() {
                                    let mut new_prefix = [0u8; 4];
                                    rand::rngs::OsRng.fill_bytes(&mut new_prefix);
                                    let mut sid_bytes = [0u8; 4];
                                    rand::rngs::OsRng.fill_bytes(&mut sid_bytes);
                                    s.session_crypto.lock().unwrap().rotate(
                                        new_key,
                                        new_prefix,
                                        u32::from_be_bytes(sid_bytes),
                                    );
                                    *s.nonce_prefix.lock().unwrap() = new_prefix;
                                }
                                snap.last_error = None;
                            }
                            EngineCommand::SetDevice(selector) => {
                                current_cfg.device = selector.clone();
                                if let Some(s) = stream_opt.as_mut() {
                                    drop(s.cap_handle.take());
                                    let b = capture::default_backend();
                                    match b.start_loopback(
                                        selector.as_deref(),
                                        s.cap_tx.clone(),
                                        s.cap_pool.clone(),
                                    ) {
                                        Ok((info, handle)) => {
                                            s.cap_handle = Some(handle);
                                            snap.active_device_name = info.name;
                                            snap.available_devices =
                                                Arc::new(b.list_output_devices().unwrap_or_default());
                                            snap.capture_running = true;
                                            snap.last_error = None;
                                        }
                                        Err(e) => {
                                            snap.capture_running = false;
                                            snap.last_error = Some(format!("Failed to switch audio device: {e}"));
                                        }
                                    }
                                } else {
                                    snap.active_device_name = selector.unwrap_or_else(|| "Default".to_string());
                                }
                            }
                            EngineCommand::SetPreferredCodec(codec) => {
                                current_cfg.codec = codec;
                                snap.preferred_codec = codec;
                                if let Some(s) = stream_opt.as_ref() {
                                    s.preferred_codec.store(if codec == CodecKind::Opus { 1 } else { 0 }, Ordering::Relaxed);
                                }
                            }
                            EngineCommand::ApplyCodecNow => {
                                if let Some(s) = stream_opt.as_ref() {
                                    let _ = s.server.control_tx.send(ServerControl::Reconnect { target: None });
                                    info!("Reconnecting phones to apply codec change");
                                }
                            }
                            EngineCommand::SetVolume(pct) => {
                                current_cfg.volume_pct = pct.min(150);
                                if let Some(s) = stream_opt.as_ref() {
                                    s.server.volume_pct.store(current_cfg.volume_pct, Ordering::Relaxed);
                                    let _ = s.server.control_tx.send(ServerControl::Volume {
                                        pct: current_cfg.volume_pct,
                                        muted: current_cfg.muted,
                                    });
                                }
                            }
                            EngineCommand::SetMuted(muted) => {
                                current_cfg.muted = muted;
                                if let Some(s) = stream_opt.as_ref() {
                                    s.server.muted.store(muted, Ordering::Relaxed);
                                    let _ = s.server.control_tx.send(ServerControl::Volume {
                                        pct: current_cfg.volume_pct,
                                        muted,
                                    });
                                }
                            }
                            EngineCommand::SetDefaultBufferMode(mode) => {
                                current_cfg.default_buffer_mode = mode;
                                if let Some(s) = stream_opt.as_ref() {
                                    *s.server.default_mode.lock().unwrap() = mode;
                                }
                            }
                            EngineCommand::SetLockBufferMode(lock) => {
                                current_cfg.lock_buffer_mode = lock;
                                if let Some(s) = stream_opt.as_ref() {
                                    s.server.lock_mode.store(lock, Ordering::Relaxed);
                                    let _ = s.server.control_tx.send(ServerControl::Mode {
                                        mode: None,
                                        lock,
                                    });
                                }
                            }
                            EngineCommand::ApplyBufferMode(mode) => {
                                if let Some(s) = stream_opt.as_ref() {
                                    let _ = s.server.control_tx.send(ServerControl::Mode {
                                        mode: Some(mode),
                                        lock: current_cfg.lock_buffer_mode,
                                    });
                                }
                            }
                            EngineCommand::DisconnectDevice(sel) => {
                                let hold = Duration::from_secs(current_cfg.disconnect_hold_secs);
                                let target = pairing.lock().unwrap().disconnect_device(&sel, hold);
                                match target {
                                    Some(id) => {
                                        if let Some(s) = stream_opt.as_ref() {
                                            let _ = s.server.control_tx.send(ServerControl::Disconnect {
                                                target: Some(id),
                                                hold_secs: hold.as_secs(),
                                            });
                                        }
                                        snap.last_error = None;
                                    }
                                    None => {
                                        snap.last_error = Some(format!("No matching device for '{sel}'"));
                                    }
                                }
                            }
                            EngineCommand::DisconnectAll => {
                                let hold = Duration::from_secs(current_cfg.disconnect_hold_secs);
                                pairing.lock().unwrap().disconnect_all(hold);
                                if let Some(s) = stream_opt.as_ref() {
                                    let _ = s.server.control_tx.send(ServerControl::Disconnect {
                                        target: None,
                                        hold_secs: hold.as_secs(),
                                    });
                                }
                            }
                            EngineCommand::StartCaSetup(port) => {
                                if let Some(tx) = ca_shutdown_tx.take() {
                                    let _ = tx.send(());
                                }
                                let (tx, rx) = oneshot::channel();
                                let ca_addr = SocketAddr::new(current_cfg.bind_ip, port);
                                let tls_ca = tls_mat.clone();
                                tokio::spawn(async move {
                                    if let Err(e) = server::ca_http::run_ca_http_server_with_shutdown(ca_addr, &tls_ca, rx).await {
                                        error!(error = %e, "CA HTTP server error");
                                    }
                                });
                                ca_shutdown_tx = Some(tx);
                                snap.ca_setup_url = Some(format!("http://{}:{}/", current_cfg.bind_ip, port));
                            }
                            EngineCommand::StopCaSetup => {
                                if let Some(tx) = ca_shutdown_tx.take() {
                                    let _ = tx.send(());
                                }
                                snap.ca_setup_url = None;
                            }
                            EngineCommand::RefreshDevices => {
                                let b = capture::default_backend();
                                snap.available_devices = Arc::new(b.list_output_devices().unwrap_or_default());
                            }
                            EngineCommand::Shutdown => {
                                stop_stream_runtime(&mut stream_opt, &mut ca_shutdown_tx, &mut snap);
                                break;
                            }
                        }
                        refresh_pairing(&pairing, &mut snap);
                        refresh_status(&stream_opt, &mut silence_since, &mut snap);
                        let _ = snapshot_tx.send(Arc::new(snap.clone()));
                    }
                    _ = refresh_iv.tick() => {
                        tick_count = tick_count.wrapping_add(1);
                        refresh_status(&stream_opt, &mut silence_since, &mut snap);
                        // Pairing/device data changes at human speed; refresh it at
                        // 5 Hz instead of 10 Hz so the snapshot loop stays cheap.
                        if tick_count.is_multiple_of(2) {
                            refresh_pairing(&pairing, &mut snap);
                        }
                        let _ = snapshot_tx.send(Arc::new(snap.clone()));

                        if tick_count.is_multiple_of(100) {
                            if let Some(s) = stream_opt.as_ref() {
                                log_10s_metrics(&s.metrics, &s.telemetry);
                                log_10s_status(&snap, s);
                            }
                            log_10s_clients(&snap);
                        }
                    }
                }
            }
        });

        Ok(Self {
            cmd_tx,
            snapshot_rx,
        })
    }

    pub fn send(&self, cmd: EngineCommand) {
        let _ = self.cmd_tx.send(cmd);
    }

    pub fn subscribe(&self) -> watch::Receiver<Arc<EngineSnapshot>> {
        self.snapshot_rx.clone()
    }

    /// Cheap snapshot handle; clone bumps an `Arc`, it never deep-copies device lists.
    pub fn snapshot(&self) -> Arc<EngineSnapshot> {
        self.snapshot_rx.borrow().clone()
    }
}

fn advertised_ip(cfg: &AppConfig) -> IpAddr {
    if cfg.bind_ip.is_unspecified() {
        crate::config::detect_default_lan_ip().unwrap_or(cfg.bind_ip)
    } else {
        cfg.bind_ip
    }
}

fn urls_for(cfg: &AppConfig) -> (String, String) {
    let ip = advertised_ip(cfg);
    (
        format!("https://{}:{}/", MDNS_HOSTNAME, cfg.port),
        format!("https://{}:{}/", ip, cfg.port),
    )
}

fn start_stream_runtime(
    cfg: &AppConfig,
    tls: &crypto::certs::TlsMaterial,
    pairing: &Arc<Mutex<PairingManager>>,
    kick_rx: &watch::Receiver<u64>,
) -> std::result::Result<(ActiveStream, String), (String, String)> {
    // Probe port availability before spawning so bind errors are reported immediately.
    let https_addr = SocketAddr::new(cfg.bind_ip, cfg.port);
    if let Err(e) = std::net::TcpListener::bind(https_addr) {
        return Err((
            "PORT_IN_USE".to_string(),
            format!("Port {} is in use ({e}). Change the port in Settings.", cfg.port),
        ));
    }

    let advertise_ip = advertised_ip(cfg);
    let mdns = match MdnsAdvertiser::start(advertise_ip, cfg.port) {
        Ok(advertiser) => {
            info!(
                host = MDNS_HOSTNAME,
                ip = %advertise_ip,
                port = cfg.port,
                "mDNS name advertised"
            );
            Some(advertiser)
        }
        Err(e) => {
            warn!(error = %e, "mDNS advertisement failed; falling back to the IP URL");
            None
        }
    };

    let initial_key = pairing.lock().unwrap().session_key();
    let session_crypto = Arc::new(Mutex::new(SessionCrypto::from_key(initial_key)));
    let nonce_prefix = Arc::new(Mutex::new(session_crypto.lock().unwrap().nonce_prefix()));
    let force_rekey = Arc::new(AtomicBool::new(false));
    run_crypto_startup_benchmark(initial_key);

    let backend = capture::default_backend();
    let (cap_tx, cap_rx) = mpsc::channel::<CapturedAudio>(32);
    let cap_pool = BufferPool::default();
    let (dev_info, cap_handle) = backend
        .start_loopback(cfg.device.as_deref(), cap_tx.clone(), cap_pool.clone())
        .map_err(|e| ("CAPTURE_FAILED".to_string(), format!("Audio capture failed: {e}")))?;

    info!(
        device = %dev_info.name,
        sample_rate = dev_info.sample_rate,
        channels = dev_info.channels,
        "Capturing system audio (steady 20ms pacing)"
    );

    let (opus_tx, _) = broadcast::channel::<Bytes>(50);
    let (pcm_tx, _) = broadcast::channel::<Bytes>(50);
    let opus_subs = Arc::new(AtomicUsize::new(0));
    let pcm_subs = Arc::new(AtomicUsize::new(0));
    let telemetry = Arc::new(PacerTelemetry::default());

    let pacer_handle = spawn_paced_pipeline_with_telemetry(
        cap_rx,
        opus_tx.clone(),
        pcm_tx.clone(),
        opus_subs.clone(),
        pcm_subs.clone(),
        session_crypto.clone(),
        pairing.clone(),
        nonce_prefix.clone(),
        cfg.capture_buffer_ms,
        force_rekey.clone(),
        cap_pool.clone(),
        telemetry.clone(),
    );

    let metrics = Arc::new(ServerMetrics::default());
    let active_clients = Arc::new(AtomicUsize::new(0));
    let preferred_codec = Arc::new(AtomicU8::new(if cfg.codec == CodecKind::Opus { 1 } else { 0 }));
    let (control_tx, _) = broadcast::channel::<ServerControl>(16);
    let volume_pct = Arc::new(AtomicU8::new(cfg.volume_pct.min(150)));
    let muted = Arc::new(AtomicBool::new(cfg.muted));
    let default_mode = Arc::new(Mutex::new(cfg.default_buffer_mode));
    let lock_mode = Arc::new(AtomicBool::new(cfg.lock_buffer_mode));

    let mut allowed_origins = vec![
        format!("https://{}:{}", advertise_ip, cfg.port),
        format!("https://{}:{}", cfg.hostname, cfg.port),
        format!("https://{}.local:{}", cfg.hostname, cfg.port),
        format!("https://{}:{}", MDNS_HOSTNAME, cfg.port),
    ];
    if cfg.port == 443 {
        allowed_origins.push(format!("https://{advertise_ip}"));
        allowed_origins.push(format!("https://{}", cfg.hostname));
        allowed_origins.push(format!("https://{}.local", cfg.hostname));
        allowed_origins.push(format!("https://{MDNS_HOSTNAME}"));
    }
    allowed_origins.sort();
    allowed_origins.dedup();

    let state = ServerState {
        opus_tx,
        pcm_tx,
        opus_subs,
        pcm_subs,
        preferred_codec: preferred_codec.clone(),
        active_clients: active_clients.clone(),
        max_clients: cfg.max_clients,
        pairing: pairing.clone(),
        session_crypto: session_crypto.clone(),
        force_rekey: force_rekey.clone(),
        kick_rx: kick_rx.clone(),
        nonce_prefix: nonce_prefix.clone(),
        allowed_origins: Arc::new(allowed_origins),
        notify_on_connect: cfg.notify,
        capture_buffer_ms: cfg.capture_buffer_ms,
        metrics: metrics.clone(),
        sim: SimConfig {
            jitter_ms: cfg.simulate_jitter,
            loss_pct: cfg.simulate_loss,
            stall_ms: cfg.simulate_stall,
        },
        control_tx: control_tx.clone(),
        volume_pct: volume_pct.clone(),
        muted: muted.clone(),
        default_mode: default_mode.clone(),
        lock_mode: lock_mode.clone(),
    };
    let stream_server = state.clone();

    let https_handle = axum_server::Handle::new();
    let https_handle_clone = https_handle.clone();
    let tls_https = tls.clone();
    tokio::spawn(async move {
        if let Err(e) =
            server::run_https_server_with_handle(https_addr, &tls_https, state, https_handle_clone)
                .await
        {
            error!(error = %e, "HTTPS server exited");
        }
    });

    Ok((
        ActiveStream {
            cap_handle: Some(cap_handle),
            cap_tx,
            cap_pool,
            pacer_handle,
            https_handle,
            telemetry,
            metrics,
            preferred_codec,
            force_rekey,
            session_crypto,
            nonce_prefix,
            active_clients,
            max_clients: cfg.max_clients,
            server: stream_server,
            mdns,
        },
        dev_info.name,
    ))
}

fn stop_stream_runtime(
    stream_opt: &mut Option<ActiveStream>,
    ca_shutdown_tx: &mut Option<oneshot::Sender<()>>,
    snap: &mut EngineSnapshot,
) {
    if let Some(tx) = ca_shutdown_tx.take() {
        let _ = tx.send(());
    }
    snap.ca_setup_url = None;
    if let Some(mut s) = stream_opt.take() {
        drop(s.cap_handle.take());
        s.pacer_handle.abort();
        s.https_handle.graceful_shutdown(Some(Duration::from_millis(200)));
    }
    snap.status = EngineStatus::Stopped;
    snap.capture_running = false;
    snap.active_clients = 0;
    snap.silence_secs = 0.0;
    snap.mdns_active = false;
}

fn refresh_pairing(pairing: &Arc<Mutex<PairingManager>>, snap: &mut EngineSnapshot) {
    let p = pairing.lock().unwrap();
    snap.pairing_pin = p.active_pin();
    snap.pairing_ui = p.pairing_ui_state();
    snap.devices = Arc::new(p.list_devices());
    drop(p);

    snap.client_buffer_mode = snap
        .devices
        .iter()
        .find(|d| d.active)
        .and_then(|d| d.mode.as_deref())
        .and_then(JitterMode::from_wire_str);
}

fn refresh_status(
    stream_opt: &Option<ActiveStream>,
    silence_since: &mut Option<Instant>,
    snap: &mut EngineSnapshot,
) {
    let Some(s) = stream_opt else {
        return;
    };
    let clients = s.active_clients.load(Ordering::Relaxed);
    snap.active_clients = clients;
    snap.max_clients = s.max_clients;
    snap.status = if clients > 0 {
        EngineStatus::Streaming(clients)
    } else {
        EngineStatus::Running
    };
    let db = s.telemetry.level_db_x100.load(Ordering::Relaxed) as f32 / 100.0;
    if db <= -59.5 {
        let start = silence_since.get_or_insert_with(Instant::now);
        snap.silence_secs = start.elapsed().as_secs_f32();
    } else {
        *silence_since = None;
        snap.silence_secs = 0.0;
    }
}

fn log_10s_metrics(metrics: &ServerMetrics, telemetry: &PacerTelemetry) {
    let count = metrics.send_count.swap(0, Ordering::Relaxed);
    let total_us = metrics.send_total_us.swap(0, Ordering::Relaxed);
    let max_us = metrics.send_max_us.swap(0, Ordering::Relaxed);
    let avg_us = if count > 0 {
        total_us as f64 / count as f64
    } else {
        0.0
    };
    let skipped = metrics.frames_skipped.swap(0, Ordering::Relaxed);
    let lagged = metrics.lagged_events.swap(0, Ordering::Relaxed);
    let underruns = metrics.last_client_underruns.load(Ordering::Relaxed);
    let p95 = metrics.last_client_p95_gap_x10.load(Ordering::Relaxed) as f32 / 10.0;
    let max_gap = metrics.last_client_max_gap_x10.load(Ordering::Relaxed) as f32 / 10.0;
    let buf_ms = metrics.last_client_buffer_ms.load(Ordering::Relaxed);

    let (capture_avg_us, capture_n) =
        take_stage_avg(&telemetry.capture_ns, &telemetry.capture_chunks);
    let (encode_avg_us, encode_n) =
        take_stage_avg(&telemetry.encode_ns, &telemetry.encode_ops);
    let (encrypt_avg_us, encrypt_n) =
        take_stage_avg(&telemetry.encrypt_ns, &telemetry.encrypt_ops);
    let (send_avg_us, send_n) = take_stage_avg(&telemetry.send_ns, &telemetry.send_ops);

    if count > 0 || lagged > 0 {
        debug!(
            underruns,
            p95_gap_ms = format_args!("{p95:.1}"),
            max_gap_ms = format_args!("{max_gap:.1}"),
            buf_ms,
            lagged,
            skipped,
            send_avg_us = format_args!("{avg_us:.1}"),
            send_max_us = max_us,
            capture_avg_us = format_args!("{capture_avg_us:.1}"),
            capture_chunks = capture_n,
            encode_avg_us = format_args!("{encode_avg_us:.1}"),
            encode_ticks = encode_n,
            encrypt_avg_us = format_args!("{encrypt_avg_us:.1}"),
            encrypt_ticks = encrypt_n,
            broadcast_avg_us = format_args!("{send_avg_us:.1}"),
            broadcast_ticks = send_n,
            "[10S_STATS]"
        );
    }
}

/// Drain a `(total_ns, ops)` atomic pair into an average in microseconds.
fn take_stage_avg(total_ns: &AtomicU64, ops: &AtomicU64) -> (f64, u64) {
    let n = ops.swap(0, Ordering::Relaxed);
    let total = total_ns.swap(0, Ordering::Relaxed);
    let avg_us = if n > 0 {
        total as f64 / n as f64 / 1000.0
    } else {
        0.0
    };
    (avg_us, n)
}

fn log_10s_status(snap: &EngineSnapshot, stream: &ActiveStream) {
    let frames_sent = stream.telemetry.frames_sent.load(Ordering::Relaxed);
    let capture_drops = stream.telemetry.capture_queue_drops.load(Ordering::Relaxed);
    let level_db = stream.telemetry.level_db_x100.load(Ordering::Relaxed) as f32 / 100.0;
    info!(
        status = ?snap.status,
        clients = snap.active_clients,
        max_clients = snap.max_clients,
        frames_sent,
        capture_drops,
        level_db = format_args!("{level_db:.1}"),
        silence_secs = format_args!("{:.1}", snap.silence_secs),
        "[STATUS]"
    );
}

fn log_10s_clients(snap: &EngineSnapshot) {
    for d in snap.devices.iter().filter(|d| d.active) {
        info!(
            client = %d.name,
            ip = d.last_ip.as_deref().unwrap_or("n/a"),
            mode = d.mode.as_deref().unwrap_or("n/a"),
            codec = d.codec.as_deref().unwrap_or("n/a"),
            rtt_ms = d
                .rtt_ms
                .map(|r| format!("{r:.1}"))
                .unwrap_or_else(|| "n/a".into()),
            queue_frames = d.queue_depth.unwrap_or(0),
            "[CLIENT]"
        );
    }
}

fn run_crypto_startup_benchmark(key: [u8; 32]) {
    let mut bench_crypto = SessionCrypto::from_key(key);
    let dummy_frame = vec![0x5Au8; 3840];
    for _ in 0..200 {
        let _ = bench_crypto.encrypt_audio_frame(0x02, &dummy_frame);
    }
    if let Some((avg_us, max_us, count)) = bench_crypto.take_bench_stats() {
        info!(
            avg_us = format_args!("{avg_us:.2}"),
            max_us = format_args!("{max_us:.2}"),
            frames = count,
            "Startup AES-256-GCM benchmark"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stage_average_is_microseconds_and_drains_counters() {
        let total = AtomicU64::new(4_000);
        let ops = AtomicU64::new(2);
        let (avg_us, n) = take_stage_avg(&total, &ops);
        assert_eq!(n, 2);
        assert!((avg_us - 2.0).abs() < f64::EPSILON);
        assert_eq!(total.load(Ordering::Relaxed), 0);
        assert_eq!(ops.load(Ordering::Relaxed), 0);

        // No samples reports zero rather than dividing by zero.
        assert_eq!(take_stage_avg(&total, &ops), (0.0, 0));
    }
}
