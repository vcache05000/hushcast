pub mod ca_http;
pub mod ws;

use crate::audio::jitter::JitterMode;
use crate::auth::pairing::{PairingManager, PinError};
use crate::crypto::certs::TlsMaterial;
use crate::crypto::e2e::SessionCrypto;
use anyhow::{anyhow, Context, Result};
use axum::body::Body;
use axum::extract::{ConnectInfo, State};
use axum::http::{header, HeaderMap, HeaderValue, Request, Response, StatusCode};
use axum::middleware::{self, Next};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use axum_server::accept::Accept;
use axum_server::tls_rustls::{RustlsAcceptor, RustlsConfig};
use base64::{engine::general_purpose::STANDARD as BASE64_STD, Engine};
use bytes::Bytes;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use serde::Deserialize;
use std::io::BufReader;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, AtomicUsize};
use std::sync::{Arc, Mutex};
use tokio::net::TcpStream;
use tokio::sync::{broadcast, watch};
use tracing::info;

const INDEX_HTML: &str = include_str!("../../web/index.html");
const APP_JS: &str = include_str!("../../web/app.js");
const DECRYPT_WORKER_JS: &str = include_str!("../../web/decrypt-worker.js");
const WORKLET_JS: &str = include_str!("../../web/worklet-processor.js");
const ARTWORK_SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 256 256"><rect width="256" height="256" rx="48" fill="#0b0e14"/><circle cx="128" cy="128" r="68" fill="#3b82f6" opacity="0.2"/><path d="M96 92v72l68-36z" fill="#60a5fa"/></svg>"##;

/// Aggregated server-side metrics for 10s debug logging and measurement log.
#[derive(Default)]
pub struct ServerMetrics {
    pub lagged_events: AtomicU32,
    pub frames_skipped: AtomicU64,
    pub send_count: AtomicU64,
    pub send_total_us: AtomicU64,
    pub send_max_us: AtomicU64,
    pub last_client_buffer_ms: AtomicU32,
    pub last_client_p95_gap_x10: AtomicU32,
    pub last_client_max_gap_x10: AtomicU32,
    pub last_client_underruns: AtomicU32,
}

/// Developer-only network impairment simulator settings (disabled when 0).
#[derive(Debug, Clone, Copy, Default)]
pub struct SimConfig {
    pub jitter_ms: u64,
    pub loss_pct: u8,
    pub stall_ms: u64,
}

/// Runtime control broadcast from the engine to connected phones.
///
/// Sent as plaintext JSON text frames over the already TLS-protected socket
/// (no audio content or secrets).
#[derive(Debug, Clone)]
pub enum ServerControl {
    /// PC volume/mute changed; phones apply it to their output gain.
    Volume { pct: u8, muted: bool },
    /// Force a buffer mode (and optionally the phone-side lock) on connected phones.
    Mode {
        mode: Option<JitterMode>,
        lock: bool,
    },
    /// Ask phones to drop and temporarily stay away (`hold_secs`), staying paired.
    Disconnect { target: Option<String>, hold_secs: u64 },
    /// Ask phones to reconnect so they renegotiate the codec.
    Reconnect { target: Option<String> },
}

/// Shared server state for HTTPS/WSS streaming, auth, measurement logging, and E2E metadata.
#[derive(Clone)]
pub struct ServerState {
    pub opus_tx: broadcast::Sender<Bytes>,
    pub pcm_tx: broadcast::Sender<Bytes>,
    pub opus_subs: Arc<AtomicUsize>,
    pub pcm_subs: Arc<AtomicUsize>,
    pub preferred_codec: Arc<AtomicU8>,
    pub active_clients: Arc<AtomicUsize>,
    pub max_clients: usize,
    pub pairing: Arc<Mutex<PairingManager>>,
    pub session_crypto: Arc<Mutex<SessionCrypto>>,
    pub force_rekey: Arc<AtomicBool>,
    pub kick_rx: watch::Receiver<u64>,
    pub nonce_prefix: Arc<Mutex<[u8; 4]>>,
    pub allowed_origins: Arc<Vec<String>>,
    pub notify_on_connect: bool,
    pub capture_buffer_ms: u16,
    pub metrics: Arc<ServerMetrics>,
    pub sim: SimConfig,
    /// Broadcast channel for live volume/mode/disconnect/reconnect control.
    pub control_tx: broadcast::Sender<ServerControl>,
    pub volume_pct: Arc<AtomicU8>,
    pub muted: Arc<AtomicBool>,
    /// `None` = phones keep their own saved buffer mode.
    pub default_mode: Arc<Mutex<Option<JitterMode>>>,
    pub lock_mode: Arc<AtomicBool>,
}

/// Acceptor wrapper that sets TCP_NODELAY on every incoming socket before TLS handshake.
#[derive(Clone)]
struct NoDelayRustlsAcceptor {
    inner: RustlsAcceptor,
}

impl<S> Accept<TcpStream, S> for NoDelayRustlsAcceptor
where
    S: Send + 'static,
    RustlsAcceptor: Accept<TcpStream, S>,
{
    type Stream = <RustlsAcceptor as Accept<TcpStream, S>>::Stream;
    type Service = <RustlsAcceptor as Accept<TcpStream, S>>::Service;
    type Future = <RustlsAcceptor as Accept<TcpStream, S>>::Future;

    fn accept(&self, stream: TcpStream, service: S) -> Self::Future {
        let _ = stream.set_nodelay(true);
        let _ = socket2::SockRef::from(&stream).set_send_buffer_size(64 * 1024);
        self.inner.accept(stream, service)
    }
}

/// Build a TLS 1.3-only `RustlsConfig` from generated PEM material.
pub fn build_tls_config(tls: &TlsMaterial) -> Result<RustlsConfig> {
    let mut cert_reader = BufReader::new(tls.server_cert_pem.as_slice());
    let certs: Vec<CertificateDer<'static>> = rustls_pemfile::certs(&mut cert_reader)
        .collect::<std::result::Result<Vec<_>, _>>()
        .context("failed to parse server certificate PEM")?;

    let mut key_reader = BufReader::new(tls.server_key_pem.as_slice());
    let key: PrivateKeyDer<'static> = rustls_pemfile::private_key(&mut key_reader)
        .context("failed to read server private key PEM")?
        .ok_or_else(|| anyhow!("no private key found in server.key"))?;

    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut server_config = rustls::ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .context("failed to configure TLS 1.3")?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .context("failed to load server cert/key into rustls")?;

    server_config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    Ok(RustlsConfig::from_config(Arc::new(server_config)))
}

/// Build the Axum router (reusable in integration tests).
pub fn build_router(state: ServerState) -> Router {
    Router::new()
        .route("/", get(serve_index))
        .route("/app.js", get(serve_app_js))
        .route("/decrypt-worker.js", get(serve_decrypt_worker_js))
        .route("/worklet-processor.js", get(serve_worklet_js))
        .route("/artwork.svg", get(serve_artwork_svg))
        .route("/pair", post(pair_handler))
        .route("/auth/verify", post(verify_handler))
        .route("/ws", get(ws::ws_handler))
        .layer(middleware::from_fn(security_headers))
        .with_state(state)
}

/// Start the HTTPS/WSS server on `addr`.
pub async fn run_https_server(
    addr: SocketAddr,
    tls: &TlsMaterial,
    state: ServerState,
) -> Result<()> {
    run_https_server_with_handle(addr, tls, state, axum_server::Handle::new()).await
}

/// Start the HTTPS/WSS server on `addr` with a controllable `axum_server::Handle` for graceful shutdown.
pub async fn run_https_server_with_handle(
    addr: SocketAddr,
    tls: &TlsMaterial,
    state: ServerState,
    handle: axum_server::Handle,
) -> Result<()> {
    let rustls_cfg = build_tls_config(tls)?;
    let acceptor = NoDelayRustlsAcceptor {
        inner: RustlsAcceptor::new(rustls_cfg),
    };

    let app = build_router(state);

    info!(%addr, "HTTPS/WSS server listening (TLS 1.3 only, TCP_NODELAY)");
    axum_server::bind(addr)
        .handle(handle)
        .acceptor(acceptor)
        .serve(app.into_make_service_with_connect_info::<SocketAddr>())
        .await
        .context("HTTPS server exited with error")
}

#[derive(Deserialize)]
struct PairRequest {
    pin: String,
    #[serde(rename = "deviceName", default)]
    device_name: String,
}

async fn pair_handler(
    headers: HeaderMap,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    State(state): State<ServerState>,
    Json(body): Json<PairRequest>,
) -> impl IntoResponse {
    let origin = headers
        .get(header::ORIGIN)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if !state.allowed_origins.iter().any(|allowed| allowed == origin) {
        return (
            StatusCode::FORBIDDEN,
            Json(serde_json::json!({
                "code": "PAIR_ORIGIN_REJECTED",
                "message": "Invalid Origin"
            })),
        )
            .into_response();
    }

    let result = state
        .pairing
        .lock()
        .unwrap()
        .pair_with_pin(peer.ip(), &body.pin, &body.device_name);

    match result {
        Ok(creds) => (
            StatusCode::OK,
            Json(serde_json::json!({
                "clientId": creds.client_id,
                "deviceToken": creds.device_token,
                "sessionKey": BASE64_STD.encode(creds.session_key),
            })),
        )
            .into_response(),
        Err(err) => {
            let status = match err {
                PinError::PairingClosed | PinError::InvalidPin { .. } | PinError::PinInvalidated => {
                    StatusCode::UNAUTHORIZED
                }
            };
            (
                status,
                Json(serde_json::json!({
                    "code": err.code(),
                    "message": err.message(),
                })),
            )
                .into_response()
        }
    }
}

#[derive(Deserialize)]
struct VerifyRequest {
    #[serde(rename = "clientId")]
    client_id: String,
    #[serde(rename = "deviceToken")]
    device_token: String,
}

async fn verify_handler(
    headers: HeaderMap,
    State(state): State<ServerState>,
    Json(body): Json<VerifyRequest>,
) -> impl IntoResponse {
    let origin = headers
        .get(header::ORIGIN)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if !state.allowed_origins.iter().any(|allowed| allowed == origin) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let ok = state
        .pairing
        .lock()
        .unwrap()
        .verify_device_token(&body.client_id, &body.device_token);
    if ok {
        StatusCode::OK.into_response()
    } else {
        StatusCode::UNAUTHORIZED.into_response()
    }
}

async fn serve_index() -> impl IntoResponse {
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
        INDEX_HTML,
    )
}

async fn serve_app_js() -> impl IntoResponse {
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/javascript; charset=utf-8")],
        APP_JS,
    )
}

async fn serve_decrypt_worker_js() -> impl IntoResponse {
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/javascript; charset=utf-8")],
        DECRYPT_WORKER_JS,
    )
}

async fn serve_worklet_js() -> impl IntoResponse {
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/javascript; charset=utf-8")],
        WORKLET_JS,
    )
}

async fn serve_artwork_svg() -> impl IntoResponse {
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "image/svg+xml")],
        ARTWORK_SVG,
    )
}

async fn security_headers(req: Request<Body>, next: Next) -> Response<Body> {
    let mut res = next.run(req).await;
    let headers = res.headers_mut();
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(
            "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; connect-src 'self' wss:; worker-src 'self'; object-src 'none'; base-uri 'none'; frame-ancestors 'none'",
        ),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    headers.insert(
        header::HeaderName::from_static("cross-origin-opener-policy"),
        HeaderValue::from_static("same-origin"),
    );
    headers.insert(
        header::HeaderName::from_static("cross-origin-embedder-policy"),
        HeaderValue::from_static("require-corp"),
    );
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-store"),
    );
    res
}
