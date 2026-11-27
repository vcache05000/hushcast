use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use qrcode::render::unicode;
use qrcode::QrCode;
use rand::rngs::OsRng;
use rand::RngCore;
use std::collections::HashMap;
use std::net::IpAddr;
use std::time::{Duration, Instant};
use subtle::ConstantTimeEq;
use tokio::sync::watch;
use tracing::{info, warn};
use zeroize::Zeroizing;

const PAIRING_WINDOW: Duration = Duration::from_secs(120);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthError {
    PairingClosed,
    InvalidPairingToken,
    ResumeRevokedOrExpired,
    MalformedCredential,
}

impl AuthError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::PairingClosed => "AUTH_PAIRING_CLOSED",
            Self::InvalidPairingToken => "AUTH_INVALID_TOKEN",
            Self::ResumeRevokedOrExpired => "AUTH_RESUME_REVOKED",
            Self::MalformedCredential => "AUTH_MALFORMED",
        }
    }

    pub fn message(&self) -> &'static str {
        match self {
            Self::PairingClosed => "Pairing window is closed",
            Self::InvalidPairingToken => "Invalid pairing token",
            Self::ResumeRevokedOrExpired => "Resume secret expired or revoked",
            Self::MalformedCredential => "Missing or malformed credential",
        }
    }
}

#[derive(Debug)]
pub enum AuthOutcome {
    /// Authenticated via pairing token; returns newly issued `(client_id, resume_secret, generation, replace_rx)`.
    Paired {
        client_id: String,
        resume_secret: String,
        generation: u64,
        replace_rx: watch::Receiver<u64>,
    },
    /// Authenticated via existing per-client resume secret.
    /// `replaced_active` is true if an existing half-open socket for this client was replaced.
    Resumed {
        client_id: String,
        generation: u64,
        replace_rx: watch::Receiver<u64>,
        replaced_active: bool,
    },
}

struct ClientSession {
    resume_secret: Zeroizing<String>,
    active: bool,
    disconnected_at: Option<Instant>,
    generation: u64,
    replace_tx: watch::Sender<u64>,
}

/// Manages session key, single-use pairing token, per-client resume secrets with grace period,
/// pairing window, and kick/rotation.
pub struct PairingManager {
    session_key: Zeroizing<[u8; 32]>,
    pairing_token: Option<Zeroizing<String>>,
    pairing_expires_at: Option<Instant>,
    sessions: HashMap<String, ClientSession>,
    grace_duration: Duration,
    kick_tx: watch::Sender<u64>,
    kick_epoch: u64,
}

impl PairingManager {
    pub fn new_with_grace(grace_duration: Duration) -> (Self, watch::Receiver<u64>) {
        let (kick_tx, kick_rx) = watch::channel(0u64);
        let mgr = Self {
            session_key: Zeroizing::new(random_32()),
            pairing_token: Some(Zeroizing::new(random_token_b64())),
            pairing_expires_at: Some(Instant::now() + PAIRING_WINDOW),
            sessions: HashMap::new(),
            grace_duration,
            kick_tx,
            kick_epoch: 0,
        };
        (mgr, kick_rx)
    }

    pub fn new() -> (Self, watch::Receiver<u64>) {
        Self::new_with_grace(Duration::from_secs(600))
    }

    pub fn session_key(&self) -> [u8; 32] {
        *self.session_key
    }

    pub fn set_session_key(&mut self, key: [u8; 32]) {
        *self.session_key = key;
    }

    /// Open (or re-open) pairing mode for 2 minutes, generating a fresh pairing token if needed.
    pub fn open_pairing(&mut self) {
        if self.pairing_token.is_none() {
            self.pairing_token = Some(Zeroizing::new(random_token_b64()));
        }
        self.pairing_expires_at = Some(Instant::now() + PAIRING_WINDOW);
    }

    pub fn is_pairing_open(&self) -> bool {
        match (self.pairing_token.as_ref(), self.pairing_expires_at) {
            (Some(_), Some(exp)) => Instant::now() < exp,
            _ => false,
        }
    }

    /// Build the pairing URL with key and token in the URL fragment (`#k=...&t=...`).
    pub fn pairing_url(&self, bind_ip: IpAddr, port: u16) -> Option<String> {
        if !self.is_pairing_open() {
            return None;
        }
        let token = self.pairing_token.as_ref()?;
        let k_b64 = Zeroizing::new(URL_SAFE_NO_PAD.encode(*self.session_key));
        Some(format!(
            "https://{}:{}/#k={}&t={}",
            bind_ip, port, *k_b64, **token
        ))
    }

    /// Render a terminal QR code for the pairing URL if pairing mode is open.
    pub fn print_pairing_qr(&self, bind_ip: IpAddr, port: u16) {
        if let Some(url) = self.pairing_url(bind_ip, port) {
            println!("\nPairing mode open for 2 minutes. Scan with iPhone Camera:");
            if let Ok(code) = QrCode::new(url.as_bytes()) {
                let rendered = code
                    .render::<unicode::Dense1x2>()
                    .dark_color(unicode::Dense1x2::Light)
                    .light_color(unicode::Dense1x2::Dark)
                    .build();
                println!("{rendered}");
            }
            println!("Pairing URL: {url}\n");
        } else {
            println!("Pairing mode is closed. Press 'p' to open a 2-minute pairing window.");
        }
    }

    /// Expire and zeroize any disconnected client sessions past `grace_duration`.
    pub fn purge_expired_sessions(&mut self) -> usize {
        let now = Instant::now();
        let grace = self.grace_duration;
        let expired_ids: Vec<String> = self
            .sessions
            .iter()
            .filter_map(|(id, sess)| {
                if !sess.active {
                    if let Some(disc) = sess.disconnected_at {
                        if now.duration_since(disc) >= grace {
                            return Some(id.clone());
                        }
                    }
                }
                None
            })
            .collect();

        let count = expired_ids.len();
        for id in expired_ids {
            self.sessions.remove(&id);
            info!(code = "GRACE_EXPIRED", client_id = %id, "[GRACE_EXPIRED] Client resume secret expired and zeroized");
        }
        count
    }

    /// Authenticate a WebSocket connection using `token.<t>` or `resume.<id>.<sec>`.
    pub fn authenticate(&mut self, ip: IpAddr, credential: &str) -> Result<AuthOutcome, AuthError> {
        self.purge_expired_sessions();

        if let Some(presented) = credential.strip_prefix("token.") {
            if !self.is_pairing_open() {
                warn!(code = AuthError::PairingClosed.code(), %ip, "[AUTH_REJECTED] Pairing closed");
                return Err(AuthError::PairingClosed);
            }
            let expected = match self.pairing_token.as_ref() {
                Some(t) => t,
                None => {
                    return Err(AuthError::PairingClosed);
                }
            };
            if constant_time_eq_str(presented, expected) {
                // Consume the pairing token on first successful connection.
                self.pairing_token = None;
                self.pairing_expires_at = None;

                let client_id = random_id_hex();
                let resume_secret = random_token_b64();
                let (replace_tx, replace_rx) = watch::channel(1u64);
                self.sessions.insert(
                    client_id.clone(),
                    ClientSession {
                        resume_secret: Zeroizing::new(resume_secret.clone()),
                        active: true,
                        disconnected_at: None,
                        generation: 1,
                        replace_tx,
                    },
                );

                info!(code = "AUTH_PAIRED", %ip, client_id = %client_id, "[AUTH_PAIRED] Client paired");
                return Ok(AuthOutcome::Paired {
                    client_id,
                    resume_secret,
                    generation: 1,
                    replace_rx,
                });
            }
            warn!(code = AuthError::InvalidPairingToken.code(), %ip, "[AUTH_REJECTED] Invalid pairing token");
            return Err(AuthError::InvalidPairingToken);
        }

        if let Some(rest) = credential.strip_prefix("resume.") {
            if let Some((client_id, presented_secret)) = rest.split_once('.') {
                if let Some(sess) = self.sessions.get_mut(client_id) {
                    if constant_time_eq_str(presented_secret, &sess.resume_secret) {
                        let replaced_active = sess.active;
                        sess.generation += 1;
                        let gen = sess.generation;
                        sess.active = true;
                        sess.disconnected_at = None;
                        let _ = sess.replace_tx.send(gen);
                        let replace_rx = sess.replace_tx.subscribe();

                        if replaced_active {
                            info!(code = "WS_REPLACED", %ip, client_id = %client_id, generation = gen, "[WS_REPLACED] Replaced active/half-open socket");
                        } else {
                            info!(code = "AUTH_RESUMED", %ip, client_id = %client_id, generation = gen, "[AUTH_RESUMED] Client resumed within grace period");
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
            warn!(code = AuthError::ResumeRevokedOrExpired.code(), %ip, "[AUTH_REJECTED] Invalid or expired resume secret");
            return Err(AuthError::ResumeRevokedOrExpired);
        }

        warn!(code = AuthError::MalformedCredential.code(), %ip, "[AUTH_REJECTED] Malformed credential");
        Err(AuthError::MalformedCredential)
    }

    /// Mark a client session as disconnected (starting the grace timer) if `generation` matches.
    pub fn mark_disconnected(&mut self, client_id: &str, generation: u64, reason: &str) {
        if let Some(sess) = self.sessions.get_mut(client_id) {
            if sess.generation == generation && sess.active {
                sess.active = false;
                sess.disconnected_at = Some(Instant::now());
                info!(
                    code = "WS_DISCONNECTED",
                    client_id = %client_id,
                    reason = %reason,
                    grace_secs = self.grace_duration.as_secs(),
                    "[WS_DISCONNECTED] Client disconnected; grace period started"
                );
            }
        }
    }

    /// Disconnect all clients, revoke all resume secrets, and rotate session key & pairing token.
    pub fn kick_all(&mut self) -> [u8; 32] {
        self.sessions.clear();
        *self.session_key = random_32();
        self.pairing_token = Some(Zeroizing::new(random_token_b64()));
        self.pairing_expires_at = Some(Instant::now() + PAIRING_WINDOW);
        self.kick_epoch += 1;
        let _ = self.kick_tx.send(self.kick_epoch);
        info!(code = "KICK_ALL", epoch = self.kick_epoch, "[KICK_ALL] All clients kicked and secrets rotated");
        *self.session_key
    }
}

pub fn constant_time_eq_str(a: &str, b: &str) -> bool {
    a.as_bytes().ct_eq(b.as_bytes()).into()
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
    fn single_use_token_and_resume_secret_and_kick() {
        let (mut mgr, _rx) = PairingManager::new();
        let ip = IpAddr::V4(Ipv4Addr::new(192, 168, 1, 50));
        let token = mgr.pairing_token.as_ref().unwrap().to_string();

        assert!(mgr.authenticate(ip, "token.wrong").is_err());

        let outcome = mgr.authenticate(ip, &format!("token.{token}")).unwrap();
        let (cid, secret, gen) = match outcome {
            AuthOutcome::Paired {
                client_id,
                resume_secret,
                generation,
                ..
            } => (client_id, resume_secret, generation),
            _ => panic!("expected Paired"),
        };

        assert!(mgr.authenticate(ip, &format!("token.{token}")).is_err());

        mgr.mark_disconnected(&cid, gen, "wifi_drop");
        match mgr.authenticate(ip, &format!("resume.{cid}.{secret}")).unwrap() {
            AuthOutcome::Resumed {
                client_id,
                replaced_active,
                ..
            } => {
                assert_eq!(client_id, cid);
                assert!(!replaced_active);
            }
            _ => panic!("expected Resumed"),
        }

        let old_key = mgr.session_key();
        let new_key = mgr.kick_all();
        assert_ne!(old_key, new_key);
        assert!(mgr.authenticate(ip, &format!("resume.{cid}.{secret}")).is_err());
    }

    #[test]
    fn grace_period_expiry_invalidates_resume_secret() {
        let (mut mgr, _rx) = PairingManager::new_with_grace(Duration::from_millis(20));
        let ip = IpAddr::V4(Ipv4Addr::new(192, 168, 1, 51));
        let token = mgr.pairing_token.as_ref().unwrap().to_string();
        let (cid, secret, gen) = match mgr.authenticate(ip, &format!("token.{token}")).unwrap() {
            AuthOutcome::Paired {
                client_id,
                resume_secret,
                generation,
                ..
            } => (client_id, resume_secret, generation),
            _ => panic!("expected Paired"),
        };
        mgr.mark_disconnected(&cid, gen, "test_timeout");
        std::thread::sleep(Duration::from_millis(35));
        assert_eq!(
            mgr.authenticate(ip, &format!("resume.{cid}.{secret}")).unwrap_err(),
            AuthError::ResumeRevokedOrExpired
        );
    }

    #[test]
    fn repeated_failures_do_not_ban_ip() {
        let (mut mgr, _rx) = PairingManager::new();
        let ip = IpAddr::V4(Ipv4Addr::new(192, 168, 1, 77));
        let token = mgr.pairing_token.as_ref().unwrap().to_string();
        for _ in 0..10 {
            assert_eq!(
                mgr.authenticate(ip, "token.bad").unwrap_err(),
                AuthError::InvalidPairingToken
            );
        }
        assert!(mgr.authenticate(ip, &format!("token.{token}")).is_ok());
    }
}
