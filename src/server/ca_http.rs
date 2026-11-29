use crate::crypto::certs::TlsMaterial;
use anyhow::{Context, Result};
use axum::extract::State;
use axum::http::{header, StatusCode};
use axum::response::IntoResponse;
use axum::routing::get;
use axum::Router;
use std::net::SocketAddr;
use tracing::info;

#[derive(Clone)]
struct CaHttpState {
    ca_der: Vec<u8>,
    mobileconfig: Vec<u8>,
    fingerprint: String,
}

/// Optional one-time plain HTTP server on a separate port solely to download
/// the local Root CA (.crt or .mobileconfig) for iPhone onboarding.
pub async fn run_ca_http_server(addr: SocketAddr, tls: &TlsMaterial) -> Result<()> {
    let (_tx, rx) = tokio::sync::oneshot::channel();
    run_ca_http_server_with_shutdown(addr, tls, rx).await
}

/// Same as `run_ca_http_server`, but stops gracefully when `shutdown_rx` resolves.
pub async fn run_ca_http_server_with_shutdown(
    addr: SocketAddr,
    tls: &TlsMaterial,
    shutdown_rx: tokio::sync::oneshot::Receiver<()>,
) -> Result<()> {
    let state = CaHttpState {
        ca_der: tls.ca_cert_der.clone(),
        mobileconfig: tls.mobileconfig_xml.clone(),
        fingerprint: tls.ca_fingerprint_sha256.clone(),
    };

    let app = Router::new()
        .route("/", get(ca_landing))
        .route("/ca.crt", get(serve_ca_crt))
        .route("/hushcast-ca.mobileconfig", get(serve_mobileconfig))
        .with_state(state);

    info!(%addr, "One-time iOS CA download HTTP server listening");
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .context("failed to bind CA HTTP server")?;
    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            let _ = shutdown_rx.await;
        })
        .await
        .context("CA HTTP server exited with error")
}

async fn ca_landing(State(state): State<CaHttpState>) -> impl IntoResponse {
    let html = format!(
        r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<title>Hushcast iOS CA Setup</title>
<style>
  body {{ font-family: -apple-system, sans-serif; background: #0f1115; color: #f1f5f9; padding: 24px; line-height: 1.5; }}
  .btn {{ display: inline-block; padding: 14px 20px; background: #3b82f6; color: #fff; text-decoration: none; border-radius: 10px; font-weight: 600; margin: 12px 0; }}
  code {{ background: #1e293b; padding: 2px 6px; border-radius: 4px; word-break: break-all; }}
</style>
</head>
<body>
  <h1>Hushcast Local CA Setup</h1>
  <p>1. Tap below to download the iOS configuration profile:</p>
  <p><a class="btn" href="/hushcast-ca.mobileconfig">Install Hushcast CA Profile</a></p>
  <p>Or download the raw certificate: <a href="/ca.crt" style="color:#60a5fa">hushcast-ca.crt</a></p>
  <p>2. Verify SHA-256 fingerprint matches your PC terminal:<br><code>{}</code></p>
  <p>3. Open <b>Settings &gt; Profile Downloaded</b> to install it, then go to <b>Settings &gt; General &gt; About &gt; Certificate Trust Settings</b> and enable full trust.</p>
</body>
</html>"#,
        state.fingerprint
    );
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
        html,
    )
}

async fn serve_ca_crt(State(state): State<CaHttpState>) -> impl IntoResponse {
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "application/x-x509-ca-cert"),
            (
                header::CONTENT_DISPOSITION,
                "attachment; filename=\"hushcast-ca.crt\"",
            ),
        ],
        state.ca_der,
    )
}

async fn serve_mobileconfig(State(state): State<CaHttpState>) -> impl IntoResponse {
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "application/x-apple-aspen-config"),
            (
                header::CONTENT_DISPOSITION,
                "attachment; filename=\"hushcast-ca.mobileconfig\"",
            ),
        ],
        state.mobileconfig,
    )
}
