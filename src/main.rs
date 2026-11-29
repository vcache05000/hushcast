#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use anyhow::Result;
use clap::Parser;
use hushcast::capture;
use hushcast::config::{AppConfig, Cli};
use hushcast::engine::{EngineCommand, HushcastEngine};
use hushcast::logs::LogBuffer;
use hushcast::ui;
use std::path::PathBuf;
use tokio::io::{AsyncBufReadExt, BufReader};

fn main() -> Result<()> {
    let logs = hushcast::logs::init();

    let cli = Cli::parse();
    let cfg = AppConfig::load(cli)?;

    if cfg.list_devices {
        let devices = capture::default_backend().list_output_devices()?;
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

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let _guard = rt.enter();

    let engine = HushcastEngine::start(cfg.clone())?;

    if cfg.cli_mode {
        rt.block_on(run_cli_loop(engine, logs, cfg.config_dir.clone()))
    } else {
        ui::run_gui(cfg, engine, logs).map_err(|e| anyhow::anyhow!("GUI error: {e}"))?;
        std::process::exit(0);
    }
}

async fn run_cli_loop(engine: HushcastEngine, logs: LogBuffer, config_dir: PathBuf) -> Result<()> {
    let snap = engine.snapshot();
    println!("============================================================");
    println!("Hushcast TLS CA SHA-256 Fingerprint:");
    println!("  {}", snap.ca_fingerprint_sha256);
    println!("CA profile file (for AirDrop/USB): {}", snap.mobileconfig_path.display());
    if let Some(ca_url) = &snap.ca_setup_url {
        println!("iOS CA setup page (one-time): {ca_url}");
    }
    println!("============================================================");
    println!("Hushcast URL (open on iPhone Safari):");
    println!(
        "  {}",
        if snap.mdns_active {
            &snap.server_url
        } else {
            &snap.server_url_ip
        }
    );
    if snap.mdns_active {
        println!("Direct-IP fallback: {}", snap.server_url_ip);
    }
    println!("Pairing mode is closed. Press 'p' to show a 6-digit pairing PIN (2 min).");
    println!(
        "Interactive commands: [p] show 6-digit PIN (2 min) | [l] list devices | [r <#|id>] revoke device | [k] revoke all | [e] export logs | [q] quit"
    );

    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        let trimmed = line.trim();
        if trimmed.eq_ignore_ascii_case("p") {
            engine.send(EngineCommand::OpenPairing);
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            if let Some((pin, secs)) = engine.snapshot().pairing_pin.clone() {
                println!("\n============================================================");
                println!("  PAIRING PIN (valid {secs}s, single-use):  {pin}");
                println!("============================================================\n");
            }
        } else if trimmed.eq_ignore_ascii_case("l") {
            let devices = engine.snapshot().devices.clone();
            if devices.is_empty() {
                println!("No trusted devices paired yet. Press 'p' to pair a device.");
            } else {
                println!("Trusted devices:");
                for (i, d) in devices.iter().enumerate() {
                    let status = if d.active { "connected" } else { "offline" };
                    println!("  [{}] {} ({}) - {}", i + 1, d.name, d.client_id, status);
                }
                println!("Use 'r <# or id>' to revoke a device, or 'k' to revoke all.");
            }
        } else if let Some(arg) = trimmed.strip_prefix("r ").or_else(|| trimmed.strip_prefix("R ")) {
            engine.send(EngineCommand::RevokeDevice(arg.to_string()));
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            if let Some(err) = engine.snapshot().last_error.clone() {
                println!("{err}");
            } else {
                println!("Revoked device and rotated session key.");
            }
        } else if trimmed.eq_ignore_ascii_case("k") {
            engine.send(EngineCommand::RevokeAll);
            println!("Revoked all trusted devices, kicked all clients, and rotated session key.");
        } else if trimmed.eq_ignore_ascii_case("e") {
            match logs.export(&config_dir) {
                Ok(path) => println!("Logs exported to {}", path.display()),
                Err(e) => println!("Failed to export logs: {e}"),
            }
        } else if trimmed.eq_ignore_ascii_case("q") {
            println!("Shutting down...");
            engine.send(EngineCommand::Shutdown);
            break;
        }
    }

    Ok(())
}
