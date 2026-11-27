pub mod ca_http;
pub mod ws;

use crate::auth::pairing::PairingManager;
use crate::config::CodecKind;
use crate::crypto::certs::TlsMaterial;
use crate::crypto::e2e::SessionCrypto;
use anyhow::{anyhow, Context, Result};
use axum::body::Body;
use axum::http::{header, HeaderValue, Request, Response, StatusCode};
use axum::middleware::{self, Next};
use axum::response::IntoResponse;
use axum::routing::get;
use axum::Router;
use axum_server::accept::Accept;
use axum_server::tls_rustls::{RustlsAcceptor, RustlsConfig};
use bytes::Bytes;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use std::io::BufReader;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize};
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

/// Shared server state for HTTPS/WSS streaming, auth, measurement logging, and E2E metadata.
#[derive(Clone)]
pub struct ServerState {
    pub opus_tx: broadcast::Sender<Arc<Bytes>>,
    pub pcm_tx: broadcast::Sender<Arc<Bytes>>,
    pub opus_subs: Arc<AtomicUsize>,
    pub pcm_subs: Arc<AtomicUsize>,
    pub preferred_codec: CodecKind,
    pub active_clients: Arc<AtomicUsize>,
    pub max_clients: usize,
    pub pairing: Arc<Mutex<PairingManager>>,
    pub session_crypto: Arc<Mutex<SessionCrypto>>,
    pub kick_rx: watch::Receiver<u64>,
    pub nonce_prefix: Arc<Mutex<[u8; 4]>>,
    pub allowed_origins: Arc<Vec<String>>,
    pub notify_on_connect: bool,
    pub capture_buffer_ms: u16,
    pub metrics: Arc<ServerMetrics>,
    pub sim: SimConfig,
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
    let rustls_cfg = build_tls_config(tls)?;
    let acceptor = NoDelayRustlsAcceptor {
        inner: RustlsAcceptor::new(rustls_cfg),
    };

    let app = build_router(state);

    info!(%addr, "HTTPS/WSS server listening (TLS 1.3 only, TCP_NODELAY)");
    axum_server::bind(addr)
        .acceptor(acceptor)
        .serve(app.into_make_service_with_connect_info::<SocketAddr>())
        .await
        .context("HTTPS server exited with error")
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
