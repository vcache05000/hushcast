use anyhow::{Context, Result};
use clap::{Parser, ValueEnum};
use serde::{Deserialize, Serialize};
use std::net::{IpAddr, Ipv4Addr, UdpSocket};
use std::path::PathBuf;

use crate::audio::jitter::JitterMode;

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

    /// Run in terminal/CLI mode instead of launching the desktop GUI.
    #[arg(long)]
    pub cli: bool,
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
    pub start_with_windows: Option<bool>,
    pub start_minimized: Option<bool>,
    pub close_to_tray: Option<bool>,
    pub auto_start_streaming: Option<bool>,
    pub disconnect_hold_secs: Option<u64>,
    pub volume_pct: Option<u8>,
    pub muted: Option<bool>,
    pub default_buffer_mode: Option<JitterMode>,
    pub lock_buffer_mode: Option<bool>,
}

/// Resolved runtime configuration.
#[derive(Debug, Clone)]
pub struct AppConfig {
    pub list_devices: bool,
    pub cli_mode: bool,
    pub device: Option<String>,
    pub bind_ip: IpAddr,
    pub bind_explicit: bool,
    pub port: u16,
    pub ca_port: Option<u16>,
    pub codec: CodecKind,
    pub max_clients: usize,
    pub grace_minutes: u64,
    pub frame_ms: u16,
    pub capture_buffer_ms: u16,
    pub jitter_ms: u16,
    pub notify: bool,
    #[allow(dead_code)]
    pub kick: bool,
    pub simulate_jitter: u64,
    pub simulate_loss: u8,
    pub simulate_stall: u64,
    pub config_dir: PathBuf,
    pub hostname: String,
    pub start_with_windows: bool,
    pub start_minimized: bool,
    pub close_to_tray: bool,
    pub auto_start_streaming: bool,
    pub disconnect_hold_secs: u64,
    pub volume_pct: u8,
    pub muted: bool,
    /// `None` = phones keep their own saved buffer mode.
    pub default_buffer_mode: Option<JitterMode>,
    pub lock_buffer_mode: bool,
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

        let bind_explicit = cli.bind.or(file_cfg.bind).is_some();
        let bind_ip = match cli.bind.or(file_cfg.bind) {
            Some(ip) => ip,
            None => detect_default_lan_ip().unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED)),
        };

        let frame_ms = cli.frame_ms.or(file_cfg.frame_ms).unwrap_or(20);
        anyhow::ensure!(
            frame_ms == 10 || frame_ms == 20,
            "frame_ms must be 10 or 20, got {frame_ms}"
        );

        let max_clients = cli.max_clients.or(file_cfg.max_clients).unwrap_or(1).clamp(1, 8);
        let hostname = detect_hostname();

        Ok(Self {
            list_devices: cli.list_devices,
            cli_mode: cli.cli,
            device: cli.device.or(file_cfg.device),
            bind_ip,
            bind_explicit,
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
            start_with_windows: file_cfg.start_with_windows.unwrap_or(false),
            start_minimized: file_cfg.start_minimized.unwrap_or(false),
            close_to_tray: file_cfg.close_to_tray.unwrap_or(true),
            auto_start_streaming: file_cfg.auto_start_streaming.unwrap_or(true),
            disconnect_hold_secs: file_cfg.disconnect_hold_secs.unwrap_or(60),
            volume_pct: file_cfg.volume_pct.unwrap_or(100).min(150),
            muted: file_cfg.muted.unwrap_or(false),
            default_buffer_mode: file_cfg.default_buffer_mode,
            lock_buffer_mode: file_cfg.lock_buffer_mode.unwrap_or(false),
        })
    }

    /// Atomically persist GUI/app settings to `<config_dir>/config.toml`.
    pub fn save(&self) -> Result<()> {
        std::fs::create_dir_all(&self.config_dir)
            .with_context(|| format!("failed to create {}", self.config_dir.display()))?;
        let file_cfg = FileConfig {
            device: self.device.clone(),
            bind: if self.bind_explicit { Some(self.bind_ip) } else { None },
            port: Some(self.port),
            ca_port: self.ca_port,
            codec: Some(self.codec),
            max_clients: Some(self.max_clients),
            grace_minutes: Some(self.grace_minutes),
            frame_ms: Some(self.frame_ms),
            capture_buffer_ms: Some(self.capture_buffer_ms),
            jitter_ms: Some(self.jitter_ms),
            notify: Some(self.notify),
            start_with_windows: Some(self.start_with_windows),
            start_minimized: Some(self.start_minimized),
            close_to_tray: Some(self.close_to_tray),
            auto_start_streaming: Some(self.auto_start_streaming),
            disconnect_hold_secs: Some(self.disconnect_hold_secs),
            volume_pct: Some(self.volume_pct),
            muted: Some(self.muted),
            default_buffer_mode: self.default_buffer_mode,
            lock_buffer_mode: Some(self.lock_buffer_mode),
        };
        let toml_str = toml::to_string_pretty(&file_cfg)?;
        let target = self.config_dir.join("config.toml");
        let tmp = self.config_dir.join("config.toml.tmp");
        std::fs::write(&tmp, toml_str)?;
        std::fs::rename(&tmp, &target)?;
        Ok(())
    }

    /// Reset persisted settings back to defaults (does not touch certs or trusted_devices.json).
    pub fn reset_to_defaults(&mut self) -> Result<()> {
        self.device = None;
        self.bind_explicit = false;
        self.bind_ip = detect_default_lan_ip().unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED));
        self.port = 8443;
        self.ca_port = None;
        self.codec = CodecKind::Opus;
        self.max_clients = 1;
        self.capture_buffer_ms = 30;
        self.notify = false;
        self.start_with_windows = false;
        self.start_minimized = false;
        self.close_to_tray = true;
        self.auto_start_streaming = true;
        self.disconnect_hold_secs = 60;
        self.volume_pct = 100;
        self.muted = false;
        self.default_buffer_mode = None;
        self.lock_buffer_mode = false;
        self.save()
    }
}

/// Enable or disable HKCU Run autostart on Windows.
pub fn set_start_with_windows(enabled: bool) -> Result<()> {
    #[cfg(windows)]
    {
        use std::process::Command;
        const RUN_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
        if enabled {
            let exe = std::env::current_exe()?;
            let status = Command::new("reg")
                .args(["add", RUN_KEY, "/v", "Hushcast", "/t", "REG_SZ", "/d", &format!("\"{}\"", exe.display()), "/f"])
                .status()?;
            anyhow::ensure!(status.success(), "reg add failed");
        } else {
            let _ = Command::new("reg")
                .args(["delete", RUN_KEY, "/v", "Hushcast", "/f"])
                .status();
        }
    }
    let _ = enabled;
    Ok(())
}

/// Return candidate local IPv4 addresses for interface selection.
pub fn list_local_ips() -> Vec<IpAddr> {
    let mut ips = Vec::new();
    if let Ok(ip) = detect_default_lan_ip() {
        ips.push(ip);
    }
    if let Ok(host) = std::net::TcpListener::bind("0.0.0.0:0") {
        let _ = host;
    }
    ips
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_config_roundtrips_pc_controls() {
        let cfg = FileConfig {
            volume_pct: Some(42),
            muted: Some(true),
            default_buffer_mode: Some(JitterMode::Min40),
            lock_buffer_mode: Some(true),
            ..Default::default()
        };
        let text = toml::to_string_pretty(&cfg).unwrap();
        assert!(text.contains("volume_pct = 42"));
        assert!(text.contains("default_buffer_mode = \"min_40\""));

        let parsed: FileConfig = toml::from_str(&text).unwrap();
        assert_eq!(parsed.volume_pct, Some(42));
        assert_eq!(parsed.muted, Some(true));
        assert_eq!(parsed.default_buffer_mode, Some(JitterMode::Min40));
        assert_eq!(parsed.lock_buffer_mode, Some(true));
    }

    #[test]
    fn unset_default_buffer_mode_keeps_phone_choice() {
        let cfg = FileConfig::default();
        let text = toml::to_string_pretty(&cfg).unwrap();
        let parsed: FileConfig = toml::from_str(&text).unwrap();
        assert_eq!(parsed.default_buffer_mode, None);
    }
}
