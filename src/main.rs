use anyhow::Result;
use bytes::Bytes;
use clap::Parser;
use hushcast::audio::pacer::spawn_paced_pipeline;
use hushcast::auth::pairing::PairingManager;
use hushcast::capture;
use hushcast::config::{AppConfig, Cli};
use hushcast::crypto;
use hushcast::crypto::e2e::SessionCrypto;
use hushcast::server::{self, ServerMetrics, SimConfig};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::sync::{broadcast, mpsc};
use tracing::{debug, error, info, warn};

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "hushcast=info".into()),
        )
        .init();

    let cli = Cli::parse();
    let cfg = AppConfig::load(cli)?;
    let backend = capture::default_backend();

    if cfg.list_devices {
        let devices = backend.list_output_devices()?;
        println!("Available audio output devices:");
        for d in devices {
            let marker = if d.is_default { " (default)" } else { "" };
            println!(
                "  [{}] {}{} — {} Hz, {} ch",
                d.index, d.name, marker, d.sample_rate, d.channels
            );
        }
        return Ok(());
    }

    if cfg.simulate_jitter > 0 || cfg.simulate_loss > 0 || cfg.simulate_stall > 0 {
        warn!(
            jitter_ms = cfg.simulate_jitter,
            loss_pct = cfg.simulate_loss,
            stall_ms = cfg.simulate_stall,
            "[DEV SIMULATOR] Network impairment simulation is ACTIVE"
        );
    }

    let tls = crypto::certs::ensure_tls_material(&cfg.config_dir, cfg.bind_ip, &cfg.hostname)?;
    println!("============================================================");
    println!("Hushcast TLS CA SHA-256 Fingerprint:");
    println!("  {}", tls.ca_fingerprint_sha256);
    println!("CA profile file (for AirDrop/USB): {}", tls.mobileconfig_path.display());
    println!("============================================================");

    if let Some(ca_port) = cfg.ca_port {
        let ca_addr = SocketAddr::new(cfg.bind_ip, ca_port);
        let tls_clone = tls.clone();
        println!("iOS CA setup page (one-time): http://{}:{}/", cfg.bind_ip, ca_port);
        tokio::spawn(async move {
            if let Err(e) = server::ca_http::run_ca_http_server(ca_addr, &tls_clone).await {
                error!(error = %e, "CA HTTP server error");
            }
        });
    }

    let (pairing_mgr, kick_rx) =
        PairingManager::new_with_grace(Duration::from_secs(cfg.grace_minutes * 60));
    let initial_key = pairing_mgr.session_key();
    let pairing = Arc::new(Mutex::new(pairing_mgr));

    let session_crypto = Arc::new(Mutex::new(SessionCrypto::from_key(initial_key)));
    let nonce_prefix = Arc::new(Mutex::new(session_crypto.lock().unwrap().nonce_prefix()));

    run_crypto_startup_benchmark(initial_key);

    {
        let p = pairing.lock().unwrap();
        p.print_pairing_qr(cfg.bind_ip, cfg.port);
    }
    println!(
        "Interactive commands: [p] open pairing QR (2 min) | [k] kick all & rotate key | [q] quit"
    );

    let (cap_tx, cap_rx) = mpsc::channel(32);
    let (dev_info, _cap_handle) = backend.start_loopback(cfg.device.as_deref(), cap_tx)?;
    info!(
        device = %dev_info.name,
        sample_rate = dev_info.sample_rate,
        channels = dev_info.channels,
        grace_minutes = cfg.grace_minutes,
        "Capturing system audio (steady 20ms pacing)"
    );

    // 50 frames * 20 ms = 1000 ms per-client broadcast queue
    let (opus_tx, _) = broadcast::channel::<Arc<Bytes>>(50);
    let (pcm_tx, _) = broadcast::channel::<Arc<Bytes>>(50);
    let opus_subs = Arc::new(AtomicUsize::new(0));
    let pcm_subs = Arc::new(AtomicUsize::new(0));

    spawn_paced_pipeline(
        cap_rx,
        opus_tx.clone(),
        pcm_tx.clone(),
        opus_subs.clone(),
        pcm_subs.clone(),
        session_crypto.clone(),
        pairing.clone(),
        nonce_prefix.clone(),
        cfg.capture_buffer_ms,
    );

    // Grace period expiry sweeper (every 15s) + 10s aggregated stats logger.
    let pairing_sweeper = pairing.clone();
    let metrics = Arc::new(ServerMetrics::default());
    let metrics_log = metrics.clone();
    tokio::spawn(async move {
        let mut iv = tokio::time::interval(Duration::from_secs(10));
        loop {
            iv.tick().await;
            pairing_sweeper.lock().unwrap().purge_expired_sessions();

            let count = metrics_log.send_count.swap(0, Ordering::Relaxed);
            let total_us = metrics_log.send_total_us.swap(0, Ordering::Relaxed);
            let max_us = metrics_log.send_max_us.swap(0, Ordering::Relaxed);
            let avg_us = if count > 0 { total_us as f64 / count as f64 } else { 0.0 };
            let skipped = metrics_log.frames_skipped.swap(0, Ordering::Relaxed);
            let lagged = metrics_log.lagged_events.swap(0, Ordering::Relaxed);
            let underruns = metrics_log.last_client_underruns.load(Ordering::Relaxed);
            let p95 = metrics_log.last_client_p95_gap_x10.load(Ordering::Relaxed) as f32 / 10.0;
            let max_gap = metrics_log.last_client_max_gap_x10.load(Ordering::Relaxed) as f32 / 10.0;
            let buf_ms = metrics_log.last_client_buffer_ms.load(Ordering::Relaxed);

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
                    "[10S_STATS]"
                );
            }
        }
    });

    // Interactive stdin hotkey handler.
    let pairing_hotkey = pairing.clone();
    let crypto_hotkey = session_crypto.clone();
    let prefix_hotkey = nonce_prefix.clone();
    let bind_ip = cfg.bind_ip;
    let port = cfg.port;
    tokio::spawn(async move {
        let mut lines = BufReader::new(tokio::io::stdin()).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            match line.trim() {
                "p" | "P" => {
                    let mut p = pairing_hotkey.lock().unwrap();
                    p.open_pairing();
                    p.print_pairing_qr(bind_ip, port);
                }
                "k" | "K" => {
                    let new_key = {
                        let mut p = pairing_hotkey.lock().unwrap();
                        p.kick_all()
                    };
                    let mut new_prefix = [0u8; 4];
                    rand::RngCore::fill_bytes(&mut rand::rngs::OsRng, &mut new_prefix);
                    let mut sid_bytes = [0u8; 4];
                    rand::RngCore::fill_bytes(&mut rand::rngs::OsRng, &mut sid_bytes);
                    {
                        let mut sc = crypto_hotkey.lock().unwrap();
                        sc.rotate(new_key, new_prefix, u32::from_be_bytes(sid_bytes));
                    }
                    *prefix_hotkey.lock().unwrap() = new_prefix;
                    println!("Kicked all clients and rotated session key & pairing token.");
                    let p = pairing_hotkey.lock().unwrap();
                    p.print_pairing_qr(bind_ip, port);
                }
                "q" | "Q" => {
                    println!("Shutting down...");
                    std::process::exit(0);
                }
                _ => {}
            }
        }
    });

    let mut allowed_origins = vec![
        format!("https://{}:{}", cfg.bind_ip, cfg.port),
        format!("https://{}:{}", cfg.hostname, cfg.port),
        format!("https://{}.local:{}", cfg.hostname, cfg.port),
    ];
    if cfg.port == 443 {
        allowed_origins.push(format!("https://{}", cfg.bind_ip));
        allowed_origins.push(format!("https://{}", cfg.hostname));
        allowed_origins.push(format!("https://{}.local", cfg.hostname));
    }

    let https_addr = SocketAddr::new(cfg.bind_ip, cfg.port);
    let state = server::ServerState {
        opus_tx,
        pcm_tx,
        opus_subs,
        pcm_subs,
        preferred_codec: cfg.codec,
        active_clients: Arc::new(AtomicUsize::new(0)),
        max_clients: cfg.max_clients,
        pairing,
        session_crypto,
        kick_rx,
        nonce_prefix,
        allowed_origins: Arc::new(allowed_origins),
        notify_on_connect: cfg.notify,
        capture_buffer_ms: cfg.capture_buffer_ms,
        metrics,
        sim: SimConfig {
            jitter_ms: cfg.simulate_jitter,
            loss_pct: cfg.simulate_loss,
            stall_ms: cfg.simulate_stall,
        },
    };

    server::run_https_server(https_addr, &tls, state).await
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
