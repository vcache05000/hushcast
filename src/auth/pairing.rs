use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use rand::rngs::OsRng;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::net::IpAddr;
use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use subtle::ConstantTimeEq;
use tokio::sync::watch;
use tracing::{info, warn};
use zeroize::Zeroizing;

pub const PAIRING_WINDOW: Duration = Duration::from_secs(120);
pub const MAX_PIN_ATTEMPTS: u8 = 5;
pub const REVOKED_GENERATION: u64 = u64::MAX;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthError {
    ResumeRevokedOrExpired,
    Disconnected { retry_after_secs: u64 },
    MalformedCredential,
}

impl AuthError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::ResumeRevokedOrExpired => "AUTH_RESUME_REVOKED",
            Self::Disconnected { .. } => "AUTH_DISCONNECTED",
            Self::MalformedCredential => "AUTH_MALFORMED",
        }
    }

    pub fn message(&self) -> String {
        match self {
            Self::ResumeRevokedOrExpired => "Device not paired or was revoked".into(),
            Self::Disconnected { retry_after_secs } => {
                format!("Disconnected from PC. Try again in {retry_after_secs} s.")
            }
            Self::MalformedCredential => "Missing or malformed credential".into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PinError {
    PairingClosed,
    InvalidPin { attempts_left: u8 },
    PinInvalidated,
}

impl PinError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::PairingClosed => "PAIR_CLOSED",
            Self::InvalidPin { .. } => "PAIR_INVALID_PIN",
            Self::PinInvalidated => "PAIR_PIN_LOCKED",
        }
    }

    pub fn message(&self) -> String {
        match self {
            Self::PairingClosed => "Pairing is closed on PC. Press 'p' on PC to show a PIN.".into(),
            Self::InvalidPin { attempts_left } => {
                format!("Incorrect PIN ({attempts_left} attempts left).")
            }
            Self::PinInvalidated => {
                "PIN invalidated after too many wrong attempts. Press 'p' on PC for a new PIN."
                    .into()
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct PairedDeviceCredentials {
    pub client_id: String,
    pub device_token: String,
    pub session_key: [u8; 32],
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PairingUiState {
    Closed,
    Open {
        pin: String,
        remaining_secs: u64,
        attempts_left: u8,
    },
    Locked,
    Paired {
        name: String,
    },
}

#[derive(Debug, Clone)]
pub struct DeviceSummary {
    pub client_id: String,
    pub name: String,
    pub active: bool,
    pub paired_at_unix: u64,
    pub last_ip: Option<String>,
    pub last_seen_unix: Option<u64>,
    pub connected_at_unix: Option<u64>,
    pub mode: Option<String>,
    pub codec: Option<String>,
    pub rtt_ms: Option<f32>,
    pub queue_depth: Option<usize>,
}

#[derive(Debug)]
pub enum AuthOutcome {
    /// Authenticated via persistent trusted device token.
    /// `replaced_active` is true if an existing half-open socket for this client was replaced.
    Resumed {
        client_id: String,
        generation: u64,
        replace_rx: watch::Receiver<u64>,
        replaced_active: bool,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredDevice {
    client_id: String,
    name: String,
    token_hash: String,
    paired_at_unix: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct StoredDevicesFile {
    devices: Vec<StoredDevice>,
}

struct ClientSession {
    name: String,
    token_hash: Zeroizing<String>,
    paired_at_unix: u64,
    active: bool,
    generation: u64,
    replace_tx: watch::Sender<u64>,
    last_ip: Option<String>,
    last_seen_unix: Option<u64>,
    connected_at_unix: Option<u64>,
    mode: Option<String>,
    codec: Option<String>,
    rtt_ms: Option<f32>,
    queue_depth: Option<usize>,
    /// When set, reconnects are refused until this instant (temporary PC disconnect).
    hold_until: Option<Instant>,
}

/// Manages session key, single-use 6-digit PIN pairing, persistent trusted devices,
/// and per-device or full revocation.
pub struct PairingManager {
    session_key: Zeroizing<[u8; 32]>,
    pairing_pin: Option<Zeroizing<String>>,
    pairing_expires_at: Option<Instant>,
    pin_wrong_attempts: u8,
    pin_locked: bool,
    last_paired_name: Option<String>,
    sessions: HashMap<String, ClientSession>,
    store_path: Option<PathBuf>,
    kick_tx: watch::Sender<u64>,
    kick_epoch: u64,
}

impl PairingManager {
    pub fn new() -> (Self, watch::Receiver<u64>) {
        Self::new_with_store(None)
    }

    pub fn new_with_store(store_path: Option<PathBuf>) -> (Self, watch::Receiver<u64>) {
        let (kick_tx, kick_rx) = watch::channel(0u64);
        let mut mgr = Self {
            session_key: Zeroizing::new(random_32()),
            pairing_pin: None,
            pairing_expires_at: None,
            pin_wrong_attempts: 0,
            pin_locked: false,
            last_paired_name: None,
            sessions: HashMap::new(),
            store_path,
            kick_tx,
            kick_epoch: 0,
        };
        mgr.load_devices();
        (mgr, kick_rx)
    }

    fn load_devices(&mut self) {
        let Some(path) = self.store_path.as_ref() else {
            return;
        };
        let Ok(raw) = std::fs::read_to_string(path) else {
            return;
        };
        let Ok(parsed) = serde_json::from_str::<StoredDevicesFile>(&raw) else {
            warn!(path = %path.display(), "Failed to parse trusted_devices.json; ignoring");
            return;
        };
        for dev in parsed.devices {
            let (replace_tx, _) = watch::channel(0u64);
            self.sessions.insert(
                dev.client_id,
                ClientSession {
                    name: dev.name,
                    token_hash: Zeroizing::new(dev.token_hash),
                    paired_at_unix: dev.paired_at_unix,
                    active: false,
                    generation: 0,
                    replace_tx,
                    last_ip: None,
                    last_seen_unix: None,
                    connected_at_unix: None,
                    mode: None,
                    codec: None,
                    rtt_ms: None,
                    queue_depth: None,
                    hold_until: None,
                },
            );
        }
        if !self.sessions.is_empty() {
            info!(
                count = self.sessions.len(),
                "Loaded persistent trusted devices"
            );
        }
    }

    fn save_devices(&self) {
        let Some(path) = self.store_path.as_ref() else {
            return;
        };
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let mut devices: Vec<StoredDevice> = self
            .sessions
            .iter()
            .map(|(id, s)| StoredDevice {
                client_id: id.clone(),
                name: s.name.clone(),
                token_hash: s.token_hash.to_string(),
                paired_at_unix: s.paired_at_unix,
            })
            .collect();
        devices.sort_by_key(|d| d.paired_at_unix);
        let file = StoredDevicesFile { devices };
        if let Ok(json) = serde_json::to_string_pretty(&file) {
            let tmp = path.with_extension("json.tmp");
            if std::fs::write(&tmp, json).is_ok() {
                let _ = std::fs::rename(&tmp, path);
            }
        }
    }

    pub fn session_key(&self) -> [u8; 32] {
        *self.session_key
    }

    pub fn set_session_key(&mut self, key: [u8; 32]) {
        *self.session_key = key;
    }

    /// Open pairing mode for 2 minutes with a fresh random 6-digit PIN.
    pub fn open_pairing(&mut self) -> String {
        let pin = random_6_digit_pin();
        self.pairing_pin = Some(Zeroizing::new(pin.clone()));
        self.pairing_expires_at = Some(Instant::now() + PAIRING_WINDOW);
        self.pin_wrong_attempts = 0;
        self.pin_locked = false;
        self.last_paired_name = None;
        pin
    }

    pub fn close_pairing(&mut self) {
        self.pairing_pin = None;
        self.pairing_expires_at = None;
        self.pin_wrong_attempts = 0;
        self.pin_locked = false;
        self.last_paired_name = None;
    }

    pub fn pairing_ui_state(&self) -> PairingUiState {
        if let Some((pin, remaining_secs)) = self.active_pin() {
            return PairingUiState::Open {
                pin,
                remaining_secs,
                attempts_left: MAX_PIN_ATTEMPTS.saturating_sub(self.pin_wrong_attempts),
            };
        }
        if self.pin_locked {
            return PairingUiState::Locked;
        }
        if let Some(name) = &self.last_paired_name {
            return PairingUiState::Paired { name: name.clone() };
        }
        PairingUiState::Closed
    }

    pub fn is_pairing_open(&self) -> bool {
        match (self.pairing_pin.as_ref(), self.pairing_expires_at) {
            (Some(_), Some(exp)) => Instant::now() < exp,
            _ => false,
        }
    }

    /// Return the active 6-digit pairing PIN and remaining seconds if pairing is open.
    pub fn active_pin(&self) -> Option<(String, u64)> {
        let pin = self.pairing_pin.as_ref()?;
        let exp = self.pairing_expires_at?;
        let rem = exp.checked_duration_since(Instant::now())?;
        Some((pin.to_string(), rem.as_secs()))
    }

    pub fn print_pairing_status(&self) {
        if self.is_pairing_open() {
            if let Some(pin) = self.pairing_pin.as_ref() {
                println!("\n============================================================");
                println!("  PAIRING PIN (valid 2 min, single-use):  {}", **pin);
                println!("============================================================\n");
            }
        } else {
            println!("Pairing mode is closed. Press 'p' to show a 6-digit pairing PIN (2 min).");
        }
    }

    /// Verify a 6-digit PIN and issue persistent device credentials.
    /// Invalidates the PIN on success (single-use) or after `MAX_PIN_ATTEMPTS` wrong guesses.
    pub fn pair_with_pin(
        &mut self,
        ip: IpAddr,
        presented_pin: &str,
        device_name: &str,
    ) -> Result<PairedDeviceCredentials, PinError> {
        if !self.is_pairing_open() {
            self.pairing_pin = None;
            self.pairing_expires_at = None;
            warn!(code = "PAIR_CLOSED", %ip, "[AUTH_REJECTED] Pairing attempt while closed");
            return Err(PinError::PairingClosed);
        }

        let expected = match self.pairing_pin.as_ref() {
            Some(p) => p,
            None => return Err(PinError::PairingClosed),
        };

        let trimmed = presented_pin.trim();
        if trimmed.len() == 6 && constant_time_eq_str(trimmed, expected) {
            let clean_name = sanitize_device_name(device_name);
            self.pairing_pin = None;
            self.pairing_expires_at = None;
            self.pin_wrong_attempts = 0;
            self.pin_locked = false;
            self.last_paired_name = Some(clean_name.clone());

            let client_id = random_id_hex();
            let device_token = random_token_b64();
            let token_hash = sha256_hex(&device_token);
            let now_unix = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);

            let (replace_tx, _) = watch::channel(0u64);
            self.sessions.insert(
                client_id.clone(),
                ClientSession {
                    name: clean_name.clone(),
                    token_hash: Zeroizing::new(token_hash),
                    paired_at_unix: now_unix,
                    active: false,
                    generation: 0,
                    replace_tx,
                    last_ip: Some(ip.to_string()),
                    last_seen_unix: Some(now_unix),
                    connected_at_unix: None,
                    mode: None,
                    codec: None,
                    rtt_ms: None,
                    queue_depth: None,
                    hold_until: None,
                },
            );
            self.save_devices();

            info!(
                code = "AUTH_PAIRED",
                %ip,
                client_id = %client_id,
                device = %clean_name,
                "[AUTH_PAIRED] Trusted device paired via PIN"
            );

            return Ok(PairedDeviceCredentials {
                client_id,
                device_token,
                session_key: *self.session_key,
            });
        }

        self.pin_wrong_attempts = self.pin_wrong_attempts.saturating_add(1);
        if self.pin_wrong_attempts >= MAX_PIN_ATTEMPTS {
            self.pairing_pin = None;
            self.pairing_expires_at = None;
            self.pin_wrong_attempts = 0;
            self.pin_locked = true;
            warn!(
                code = "PAIR_PIN_LOCKED",
                %ip,
                "[AUTH_PIN_LOCKED] Pairing PIN invalidated after {} failed attempts",
                MAX_PIN_ATTEMPTS
            );
            return Err(PinError::PinInvalidated);
        }

        let attempts_left = MAX_PIN_ATTEMPTS - self.pin_wrong_attempts;
        warn!(
            code = "PAIR_INVALID_PIN",
            %ip,
            attempts_left,
            "[AUTH_REJECTED] Wrong pairing PIN"
        );
        Err(PinError::InvalidPin { attempts_left })
    }

    /// Check if a `(client_id, device_token)` pair is a currently trusted device (read-only).
    pub fn verify_device_token(&self, client_id: &str, device_token: &str) -> bool {
        let presented_hash = sha256_hex(device_token);
        self.sessions
            .get(client_id)
            .map(|s| constant_time_eq_str(&presented_hash, &s.token_hash))
            .unwrap_or(false)
    }

    /// Authenticate a WebSocket connection using `resume.<client_id>.<device_token>`.
    pub fn authenticate(&mut self, ip: IpAddr, credential: &str) -> Result<AuthOutcome, AuthError> {
        if let Some(rest) = credential.strip_prefix("resume.") {
            if let Some((client_id, presented_secret)) = rest.split_once('.') {
                let presented_hash = sha256_hex(presented_secret);
                if let Some(sess) = self.sessions.get_mut(client_id) {
                    if constant_time_eq_str(&presented_hash, &sess.token_hash) {
                        if let Some(until) = sess.hold_until {
                            let now = Instant::now();
                            if now < until {
                                let retry_after_secs = (until - now).as_secs().max(1);
                                warn!(
                                    code = "AUTH_DISCONNECTED",
                                    %ip,
                                    client_id = %client_id,
                                    retry_after_secs,
                                    "[AUTH_REJECTED] Device is temporarily disconnected by the PC"
                                );
                                return Err(AuthError::Disconnected { retry_after_secs });
                            }
                            sess.hold_until = None;
                        }
                        let replaced_active = sess.active;
                        sess.generation = sess.generation.saturating_add(1);
                        let gen = sess.generation;
                        sess.active = true;
                        let now_unix = SystemTime::now()
                            .duration_since(UNIX_EPOCH)
                            .map(|d| d.as_secs())
                            .unwrap_or(0);
                        sess.last_ip = Some(ip.to_string());
                        sess.last_seen_unix = Some(now_unix);
                        sess.connected_at_unix = Some(now_unix);
                        let _ = sess.replace_tx.send(gen);
                        let replace_rx = sess.replace_tx.subscribe();

                        if replaced_active {
                            info!(
                                code = "WS_REPLACED",
                                %ip,
                                client_id = %client_id,
                                generation = gen,
                                "[WS_REPLACED] Replaced active/half-open socket"
                            );
                        } else {
                            info!(
                                code = "AUTH_RESUMED",
                                %ip,
                                client_id = %client_id,
                                generation = gen,
                                "[AUTH_RESUMED] Trusted device connected"
                            );
                        }

                        return Ok(AuthOutcome::Resumed {
                            client_id: client_id.to_string(),
                            generation: gen,
                            replace_rx,
                            replaced_active,
                        });
                    }
                }
            }
            warn!(
                code = AuthError::ResumeRevokedOrExpired.code(),
                %ip,
                "[AUTH_REJECTED] Unknown or revoked device credential"
            );
            return Err(AuthError::ResumeRevokedOrExpired);
        }

        warn!(
            code = AuthError::MalformedCredential.code(),
            %ip,
            "[AUTH_REJECTED] Malformed credential"
        );
        Err(AuthError::MalformedCredential)
    }

    /// Mark a client session as disconnected if `generation` matches.
    pub fn mark_disconnected(&mut self, client_id: &str, generation: u64, reason: &str) {
        if let Some(sess) = self.sessions.get_mut(client_id) {
            if sess.generation == generation && sess.active {
                sess.active = false;
                sess.connected_at_unix = None;
                sess.last_seen_unix = Some(
                    SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .map(|d| d.as_secs())
                        .unwrap_or(0),
                );
                info!(
                    code = "WS_DISCONNECTED",
                    client_id = %client_id,
                    reason = %reason,
                    "[WS_DISCONNECTED] Trusted device disconnected"
                );
            }
        }
    }

    pub fn update_client_runtime(
        &mut self,
        client_id: &str,
        mode: Option<&str>,
        codec: Option<&str>,
        rtt_ms: Option<f32>,
        queue_depth: Option<usize>,
    ) {
        if let Some(sess) = self.sessions.get_mut(client_id) {
            if let Some(m) = mode {
                sess.mode = Some(m.to_string());
            }
            if let Some(c) = codec {
                sess.codec = Some(c.to_string());
            }
            if let Some(r) = rtt_ms {
                sess.rtt_ms = Some(r);
            }
            if let Some(q) = queue_depth {
                sess.queue_depth = Some(q);
            }
            sess.last_seen_unix = Some(
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0),
            );
        }
    }

    /// List all paired trusted devices sorted by pairing time.
    pub fn list_devices(&self) -> Vec<DeviceSummary> {
        let mut out: Vec<DeviceSummary> = self
            .sessions
            .iter()
            .map(|(id, s)| DeviceSummary {
                client_id: id.clone(),
                name: s.name.clone(),
                active: s.active,
                paired_at_unix: s.paired_at_unix,
                last_ip: s.last_ip.clone(),
                last_seen_unix: s.last_seen_unix,
                connected_at_unix: s.connected_at_unix,
                mode: s.mode.clone(),
                codec: s.codec.clone(),
                rtt_ms: s.rtt_ms,
                queue_depth: s.queue_depth,
            })
            .collect();
        out.sort_by_key(|d| d.paired_at_unix);
        out
    }

    /// Resolve a 1-based list index or `client_id` prefix to a session id.
    fn resolve_client_id(&self, selector: &str) -> Option<String> {
        let sel = selector.trim();
        if sel.is_empty() {
            return None;
        }
        if let Ok(idx) = sel.parse::<usize>() {
            let list = self.list_devices();
            idx.checked_sub(1)
                .and_then(|i| list.get(i))
                .map(|d| d.client_id.clone())
        } else {
            self.sessions
                .keys()
                .find(|id| *id == sel || id.starts_with(sel))
                .cloned()
        }
    }

    /// Drop a device's socket temporarily (it stays paired) and refuse reconnects for `hold`.
    pub fn disconnect_device(&mut self, selector: &str, hold: Duration) -> Option<String> {
        let client_id = self.resolve_client_id(selector)?;
        let hold_until = Instant::now() + hold;
        if let Some(sess) = self.sessions.get_mut(&client_id) {
            sess.hold_until = Some(hold_until);
            info!(
                code = "DEVICE_DISCONNECT_HOLD",
                client_id = %client_id,
                hold_secs = hold.as_secs(),
                "[DEVICE_DISCONNECT_HOLD] PC temporarily disconnected a trusted device"
            );
            Some(client_id)
        } else {
            None
        }
    }

    /// Drop every active device temporarily (all stay paired); returns the number of devices held.
    pub fn disconnect_all(&mut self, hold: Duration) -> usize {
        let hold_until = Instant::now() + hold;
        for sess in self.sessions.values_mut() {
            sess.hold_until = Some(hold_until);
        }
        let count = self.sessions.len();
        info!(
            code = "DEVICE_DISCONNECT_HOLD_ALL",
            count,
            hold_secs = hold.as_secs(),
            "[DEVICE_DISCONNECT_HOLD_ALL] PC temporarily disconnected all trusted devices"
        );
        count
    }

    /// Revoke a single paired device by 1-based list index or `client_id` prefix.
    /// Kicks its active socket (if any) and rotates the session key.
    pub fn revoke_device(&mut self, selector: &str) -> Option<(String, [u8; 32])> {
        let target_id = self.resolve_client_id(selector)?;

        if let Some(sess) = self.sessions.remove(&target_id) {
            let _ = sess.replace_tx.send(REVOKED_GENERATION);
            *self.session_key = random_32();
            self.save_devices();
            info!(
                code = "DEVICE_REVOKED",
                client_id = %target_id,
                "[DEVICE_REVOKED] Revoked trusted device and rotated session key"
            );
            return Some((target_id, *self.session_key));
        }
        None
    }

    /// Disconnect all clients, revoke all trusted devices, and rotate session key.
    pub fn kick_all(&mut self) -> [u8; 32] {
        self.sessions.clear();
        self.save_devices();
        *self.session_key = random_32();
        self.pairing_pin = None;
        self.pairing_expires_at = None;
        self.pin_wrong_attempts = 0;
        self.kick_epoch += 1;
        let _ = self.kick_tx.send(self.kick_epoch);
        info!(
            code = "KICK_ALL",
            epoch = self.kick_epoch,
            "[KICK_ALL] All trusted devices revoked and session key rotated"
        );
        *self.session_key
    }
}

pub fn constant_time_eq_str(a: &str, b: &str) -> bool {
    a.as_bytes().ct_eq(b.as_bytes()).into()
}

fn sha256_hex(input: &str) -> String {
    let digest = Sha256::digest(input.as_bytes());
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

fn sanitize_device_name(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|c| !c.is_control())
        .take(40)
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        "iPhone".to_string()
    } else {
        trimmed.to_string()
    }
}

fn random_32() -> [u8; 32] {
    let mut buf = [0u8; 32];
    OsRng.fill_bytes(&mut buf);
    buf
}

fn random_token_b64() -> String {
    let mut buf = [0u8; 24];
    OsRng.fill_bytes(&mut buf);
    URL_SAFE_NO_PAD.encode(buf)
}

fn random_id_hex() -> String {
    let mut buf = [0u8; 8];
    OsRng.fill_bytes(&mut buf);
    buf.iter().map(|b| format!("{b:02x}")).collect()
}

fn random_6_digit_pin() -> String {
    // Rejection sampling for uniform distribution in 0..1_000_000
    const LIMIT: u32 = (u32::MAX / 1_000_000) * 1_000_000;
    loop {
        let mut buf = [0u8; 4];
        OsRng.fill_bytes(&mut buf);
        let v = u32::from_le_bytes(buf);
        if v < LIMIT {
            return format!("{:06}", v % 1_000_000);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    #[test]
    fn constant_time_token_comparison() {
        assert!(constant_time_eq_str("abc123", "abc123"));
        assert!(!constant_time_eq_str("abc123", "abc124"));
        assert!(!constant_time_eq_str("abc123", "abc12"));
    }

    #[test]
    fn pin_starts_closed_is_single_use_and_persists_device() {
        let dir = std::env::temp_dir().join(format!("hushcast_pair_test_{}", random_id_hex()));
        let store = dir.join("trusted_devices.json");
        let ip = IpAddr::V4(Ipv4Addr::new(192, 168, 1, 50));

        let (cid, tok) = {
            let (mut mgr, _rx) = PairingManager::new_with_store(Some(store.clone()));
            assert!(!mgr.is_pairing_open());
            assert_eq!(
                mgr.pair_with_pin(ip, "123456", "iPhone").unwrap_err(),
                PinError::PairingClosed
            );

            let pin = mgr.open_pairing();
            assert_eq!(pin.len(), 6);
            assert!(mgr.is_pairing_open());

            let creds = mgr.pair_with_pin(ip, &pin, "My iPhone").unwrap();
            // Single-use: PIN is closed immediately after pairing
            assert!(!mgr.is_pairing_open());
            assert_eq!(
                mgr.pair_with_pin(ip, &pin, "Other").unwrap_err(),
                PinError::PairingClosed
            );
            (creds.client_id, creds.device_token)
        };

        // Reload from disk -> device is still trusted without re-pairing
        let (mut mgr2, _rx2) = PairingManager::new_with_store(Some(store.clone()));
        let res = mgr2.authenticate(ip, &format!("resume.{cid}.{tok}")).unwrap();
        match res {
            AuthOutcome::Resumed { client_id, .. } => assert_eq!(client_id, cid),
        }

        // Revoke single device -> rotates key and rejects future connections
        let old_key = mgr2.session_key();
        let (revoked_id, new_key) = mgr2.revoke_device("1").unwrap();
        assert_eq!(revoked_id, cid);
        assert_ne!(old_key, new_key);
        assert_eq!(
            mgr2.authenticate(ip, &format!("resume.{cid}.{tok}")).unwrap_err(),
            AuthError::ResumeRevokedOrExpired
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pin_invalidated_after_max_wrong_attempts_without_ip_ban() {
        let (mut mgr, _rx) = PairingManager::new();
        let ip = IpAddr::V4(Ipv4Addr::new(192, 168, 1, 77));
        let pin = mgr.open_pairing();
        let wrong = if pin == "000000" { "111111" } else { "000000" };

        for i in 1..MAX_PIN_ATTEMPTS {
            assert_eq!(
                mgr.pair_with_pin(ip, wrong, "Attacker").unwrap_err(),
                PinError::InvalidPin {
                    attempts_left: MAX_PIN_ATTEMPTS - i
                }
            );
            assert!(mgr.is_pairing_open());
        }

        // 5th wrong attempt invalidates the PIN completely
        assert_eq!(
            mgr.pair_with_pin(ip, wrong, "Attacker").unwrap_err(),
            PinError::PinInvalidated
        );
        assert!(!mgr.is_pairing_open());

        // Even the real old PIN no longer works
        assert_eq!(
            mgr.pair_with_pin(ip, &pin, "iPhone").unwrap_err(),
            PinError::PairingClosed
        );

        // User opens pairing again on PC -> same IP is NOT banned and can pair with new PIN
        let pin2 = mgr.open_pairing();
        assert!(mgr.pair_with_pin(ip, &pin2, "iPhone").is_ok());
    }

    #[test]
    fn temporary_disconnect_hold_rejects_reconnect_then_expires() {
        let (mut mgr, _rx) = PairingManager::new();
        let ip = IpAddr::V4(Ipv4Addr::new(192, 168, 1, 88));
        let pin = mgr.open_pairing();
        let creds = mgr.pair_with_pin(ip, &pin, "iPhone").unwrap();
        let cred = format!("resume.{}.{}", creds.client_id, creds.device_token);

        // Initial authenticate marks the device active.
        let outcome = mgr.authenticate(ip, &cred).unwrap();
        let generation = match outcome {
            AuthOutcome::Resumed { generation, .. } => generation,
        };
        mgr.mark_disconnected(&creds.client_id, generation, "test");

        let held = mgr
            .disconnect_device(&creds.client_id, Duration::from_millis(80))
            .expect("known device");
        assert_eq!(held, creds.client_id);
        assert!(matches!(
            mgr.authenticate(ip, &cred).unwrap_err(),
            AuthError::Disconnected { .. }
        ));

        std::thread::sleep(Duration::from_millis(100));
        assert!(mgr.authenticate(ip, &cred).is_ok());
        // The device was never removed, so it stays paired.
        assert_eq!(mgr.list_devices().len(), 1);
    }

    #[test]
    fn disconnect_all_holds_every_paired_device() {
        let (mut mgr, _rx) = PairingManager::new();
        let ip = IpAddr::V4(Ipv4Addr::new(192, 168, 1, 89));
        let mut creds = Vec::new();
        for name in ["iPhone A", "iPhone B"] {
            let pin = mgr.open_pairing();
            creds.push(mgr.pair_with_pin(ip, &pin, name).unwrap());
        }

        assert_eq!(mgr.disconnect_all(Duration::from_secs(60)), 2);
        for c in &creds {
            let cred = format!("resume.{}.{}", c.client_id, c.device_token);
            assert!(matches!(
                mgr.authenticate(ip, &cred).unwrap_err(),
                AuthError::Disconnected { .. }
            ));
        }
        assert_eq!(mgr.list_devices().len(), 2);
    }
}
