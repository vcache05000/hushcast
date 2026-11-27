use anyhow::{Context, Result};
use clap::{Parser, ValueEnum};
use serde::{Deserialize, Serialize};
use std::net::{IpAddr, Ipv4Addr, UdpSocket};
use std::path::PathBuf;

/// Audio codec selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum CodecKind {
    #[default]
    Pcm,
    Opus,
}

/// CLI arguments for hushcast.
#[derive(Debug, Parser)]
#[command(name = "hushcast", version, about = "Stream PC system audio E2E encrypted to iPhone Safari")]
pub struct Cli {
    /// List available audio output devices and exit.
    #[arg(long)]
    pub list_devices: bool,

    /// Output device name (substring match) or index from --list-devices.
    #[arg(short, long)]
    pub device: Option<String>,

    /// Path to TOML configuration file.
    #[arg(short, long)]
    pub config: Option<PathBuf>,

    /// LAN IP address to bind to (defaults to default-route interface IP).
    #[arg(long)]
    pub bind: Option<IpAddr>,

    /// HTTPS/WSS port to listen on.
    #[arg(short, long)]
    pub port: Option<u16>,

    /// Optional one-time HTTP port to serve the iOS CA certificate (.crt / .mobileconfig).
    #[arg(long)]
    pub ca_port: Option<u16>,

    /// Audio codec (pcm or opus).
    #[arg(long, value_enum)]
    pub codec: Option<CodecKind>,

    /// Maximum number of simultaneous connected clients.
    #[arg(long)]
    pub max_clients: Option<usize>,

    /// Session grace period in minutes after Wi-Fi/socket disconnect (default 10).
    #[arg(long)]
    pub grace_minutes: Option<u64>,

    /// Audio frame duration in milliseconds (20 ms fixed).
    #[arg(long)]
    pub frame_ms: Option<u16>,

    /// Server capture-side smoothing buffer in milliseconds (default 30).
    #[arg(long)]
    pub capture_buffer_ms: Option<u16>,

    /// Target client jitter buffer in milliseconds.
    #[arg(long)]
    pub jitter_ms: Option<u16>,

    /// Enable desktop notifications on new client connections.
    #[arg(long)]
    pub notify: bool,

    /// Kick all connected clients and rotate session key/token (when running or via control).
    #[arg(long)]
    pub kick: bool,

    /// [DEV ONLY] Simulate network jitter in ms (0 = disabled).
    #[arg(long, default_value_t = 0)]
    pub simulate_jitter: u64,

    /// [DEV ONLY] Simulate packet loss percentage 0..100 (0 = disabled).
    #[arg(long, default_value_t = 0)]
    pub simulate_loss: u8,

    /// [DEV ONLY] Simulate periodic network stalls in ms (0 = disabled).
    #[arg(long, default_value_t = 0)]
    pub simulate_stall: u64,
}

/// Persistent file configuration (optional).
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct FileConfig {
    pub device: Option<String>,
    pub bind: Option<IpAddr>,
    pub port: Option<u16>,
    pub ca_port: Option<u16>,
    pub codec: Option<CodecKind>,
    pub max_clients: Option<usize>,
    pub grace_minutes: Option<u64>,
    pub frame_ms: Option<u16>,
    pub capture_buffer_ms: Option<u16>,
    pub jitter_ms: Option<u16>,
    pub notify: Option<bool>,
}

/// Resolved runtime configuration.
#[derive(Debug, Clone)]
pub struct AppConfig {
    pub list_devices: bool,
    pub device: Option<String>,
    pub bind_ip: IpAddr,
    pub port: u16,
    pub ca_port: Option<u16>,
    #[allow(dead_code)]
    pub codec: CodecKind,
    pub max_clients: usize,
    pub grace_minutes: u64,
    pub frame_ms: u16,
    pub capture_buffer_ms: u16,
    pub jitter_ms: u16,
    #[allow(dead_code)]
    pub notify: bool,
    #[allow(dead_code)]
    pub kick: bool,
    pub simulate_jitter: u64,
    pub simulate_loss: u8,
    pub simulate_stall: u64,
    pub config_dir: PathBuf,
    pub hostname: String,
}

impl AppConfig {
    /// Load configuration from CLI flags and optional TOML file.
    pub fn load(cli: Cli) -> Result<Self> {
        let config_dir = default_config_dir()?;
        let file_cfg = if let Some(path) = &cli.config {
            let raw = std::fs::read_to_string(path)
                .with_context(|| format!("failed to read config file {}", path.display()))?;
            toml::from_str::<FileConfig>(&raw)
                .with_context(|| format!("failed to parse config file {}", path.display()))?
        } else {
            let default_path = config_dir.join("config.toml");
            if default_path.exists() {
                let raw = std::fs::read_to_string(&default_path)
                    .with_context(|| format!("failed to read {}", default_path.display()))?;
                toml::from_str::<FileConfig>(&raw)?
            } else {
                FileConfig::default()
            }
        };

        let bind_ip = match cli.bind.or(file_cfg.bind) {
            Some(ip) => ip,
            None => detect_default_lan_ip().unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED)),
        };

        let frame_ms = cli.frame_ms.or(file_cfg.frame_ms).unwrap_or(20);
        anyhow::ensure!(
            frame_ms == 10 || frame_ms == 20,
            "frame_ms must be 10 or 20, got {frame_ms}"
        );

        let max_clients = cli.max_clients.or(file_cfg.max_clients).unwrap_or(1).max(1);
        let hostname = detect_hostname();

        Ok(Self {
            list_devices: cli.list_devices,
            device: cli.device.or(file_cfg.device),
            bind_ip,
            port: cli.port.or(file_cfg.port).unwrap_or(8443),
            ca_port: cli.ca_port.or(file_cfg.ca_port),
            codec: cli.codec.or(file_cfg.codec).unwrap_or(CodecKind::Opus),
            max_clients,
            grace_minutes: cli.grace_minutes.or(file_cfg.grace_minutes).unwrap_or(10),
            frame_ms,
            capture_buffer_ms: cli.capture_buffer_ms.or(file_cfg.capture_buffer_ms).unwrap_or(30).max(1),
            jitter_ms: cli.jitter_ms.or(file_cfg.jitter_ms).unwrap_or(60),
            notify: cli.notify || file_cfg.notify.unwrap_or(false),
            kick: cli.kick,
            simulate_jitter: cli.simulate_jitter,
            simulate_loss: cli.simulate_loss.min(100),
            simulate_stall: cli.simulate_stall,
            config_dir,
            hostname,
        })
    }
}

/// Determine the per-user configuration directory.
pub fn default_config_dir() -> Result<PathBuf> {
    #[cfg(windows)]
    let base = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("USERPROFILE").map(|p| PathBuf::from(p).join("AppData").join("Roaming")))
        .context("could not locate APPDATA or USERPROFILE")?;
    #[cfg(not(windows))]
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|p| PathBuf::from(p).join(".config")))
        .context("could not locate XDG_CONFIG_HOME or HOME")?;

    Ok(base.join("hushcast"))
}

/// Detect the local IP address of the interface that holds the default route.
/// Uses a UDP socket connect without sending any packets.
pub fn detect_default_lan_ip() -> Result<IpAddr> {
    let socket = UdpSocket::bind("0.0.0.0:0")?;
    socket.connect("1.1.1.1:80")?;
    Ok(socket.local_addr()?.ip())
}

/// Detect the local machine hostname.
pub fn detect_hostname() -> String {
    std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_else(|_| "hushcast-pc".to_string())
}
