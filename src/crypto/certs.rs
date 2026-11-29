use anyhow::{Context, Result};
use base64::{engine::general_purpose::STANDARD as BASE64_STD, Engine};
use rcgen::{
    BasicConstraints, CertificateParams, CidrSubnet, DistinguishedName, DnType,
    ExtendedKeyUsagePurpose, GeneralSubtree, IsCa, KeyPair, KeyUsagePurpose, NameConstraints,
    SanType,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use tracing::info;

use crate::mdns::MDNS_HOSTNAME;

/// Bump when the certificate names/constraints change so old certs are regenerated.
const CERT_VERSION: u32 = 2;

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
struct CertMeta {
    lan_ip: String,
    hostname: String,
    #[serde(default)]
    cert_version: u32,
    ca_fingerprint_sha256: String,
}

/// Generated or loaded TLS material for the HTTPS/WSS server and iOS CA onboarding.
#[derive(Debug, Clone)]
pub struct TlsMaterial {
    pub server_cert_pem: Vec<u8>,
    pub server_key_pem: Vec<u8>,
    pub ca_cert_der: Vec<u8>,
    pub ca_fingerprint_sha256: String,
    pub mobileconfig_xml: Vec<u8>,
    pub ca_cert_path: PathBuf,
    pub mobileconfig_path: PathBuf,
}

/// Ensure a local Root CA + server certificate exist for `lan_ip` and `hostname`.
///
/// Security properties:
/// - The CA includes a Name Constraints extension restricting it to `lan_ip` and `hostname`.
/// - The CA private key is kept only in memory during signing and dropped immediately after;
///   it is never written to disk.
/// - If `lan_ip` or `hostname` changes, the entire CA + server cert chain is regenerated.
pub fn ensure_tls_material(config_dir: &Path, lan_ip: IpAddr, hostname: &str) -> Result<TlsMaterial> {
    std::fs::create_dir_all(config_dir)
        .with_context(|| format!("failed to create config dir {}", config_dir.display()))?;

    let certs_dir = config_dir.join("certs");
    std::fs::create_dir_all(&certs_dir)?;

    let meta_path = certs_dir.join("cert_meta.json");
    let ca_crt_path = certs_dir.join("hushcast-ca.crt");
    let ca_pem_path = certs_dir.join("hushcast-ca.pem");
    let mobileconfig_path = certs_dir.join("hushcast-ca.mobileconfig");
    let server_crt_path = certs_dir.join("server.crt");
    let server_key_path = certs_dir.join("server.key");

    let ip_str = lan_ip.to_string();

    if meta_path.exists()
        && ca_crt_path.exists()
        && ca_pem_path.exists()
        && server_crt_path.exists()
        && server_key_path.exists()
        && mobileconfig_path.exists()
    {
        if let Ok(raw) = std::fs::read_to_string(&meta_path) {
            if let Ok(meta) = serde_json::from_str::<CertMeta>(&raw) {
                if meta.lan_ip == ip_str
                    && meta.hostname == hostname
                    && meta.cert_version == CERT_VERSION
                {
                    return Ok(TlsMaterial {
                        server_cert_pem: std::fs::read(&server_crt_path)?,
                        server_key_pem: std::fs::read(&server_key_path)?,
                        ca_cert_der: std::fs::read(&ca_crt_path)?,
                        ca_fingerprint_sha256: meta.ca_fingerprint_sha256,
                        mobileconfig_xml: std::fs::read(&mobileconfig_path)?,
                        ca_cert_path: ca_crt_path,
                        mobileconfig_path,
                    });
                }
            }
        }
        info!("LAN IP, hostname, or certificate schema changed; regenerating local CA and server certificate");
    }

    // 1. Generate ephemeral CA keypair in memory (never written to disk).
    let ca_key = KeyPair::generate()?;
    let mut ca_params = CertificateParams::default();
    let mut ca_dn = DistinguishedName::new();
    ca_dn.push(DnType::CommonName, format!("Hushcast Local CA ({hostname})"));
    ca_dn.push(DnType::OrganizationName, "Hushcast Local");
    ca_params.distinguished_name = ca_dn;
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
    ca_params.key_usages = vec![
        KeyUsagePurpose::KeyCertSign,
        KeyUsagePurpose::CrlSign,
    ];

    // Name Constraints limiting the CA to this PC's LAN IP and hostname.
    let ip_cidr = match lan_ip {
        IpAddr::V4(v4) => CidrSubnet::V4(v4.octets(), [255, 255, 255, 255]),
        IpAddr::V6(v6) => CidrSubnet::V6(v6.octets(), [0xff; 16]),
    };
    let mut dns_permitted = vec![hostname.to_string()];
    if !hostname.ends_with(".local") {
        dns_permitted.push(format!("{hostname}.local"));
    }
    dns_permitted.push(MDNS_HOSTNAME.to_string());
    dns_permitted.sort();
    dns_permitted.dedup();

    let mut permitted = vec![GeneralSubtree::IpAddress(ip_cidr)];
    permitted.extend(dns_permitted.into_iter().map(GeneralSubtree::DnsName));
    ca_params.name_constraints = Some(NameConstraints {
        permitted_subtrees: permitted,
        excluded_subtrees: vec![],
    });

    let ca_cert = ca_params.self_signed(&ca_key)?;
    let ca_cert_der = ca_cert.der().to_vec();
    let ca_cert_pem = ca_cert.pem().into_bytes();
    let ca_fingerprint_sha256 = sha256_colon_hex(&ca_cert_der);

    // 2. Generate server keypair and certificate signed by the CA.
    let server_key = KeyPair::generate()?;
    let mut server_params = CertificateParams::new(vec![hostname.to_string()])?;
    let mut server_dn = DistinguishedName::new();
    server_dn.push(DnType::CommonName, ip_str.clone());
    server_params.distinguished_name = server_dn;

    let mut dns_sans = vec![hostname.to_string()];
    if !hostname.ends_with(".local") {
        dns_sans.push(format!("{hostname}.local"));
    }
    dns_sans.push(MDNS_HOSTNAME.to_string());
    dns_sans.sort();
    dns_sans.dedup();

    server_params.subject_alt_names = vec![SanType::IpAddress(lan_ip)];
    for name in dns_sans {
        server_params
            .subject_alt_names
            .push(SanType::DnsName(name.try_into()?));
    }
    server_params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    server_params.key_usages = vec![
        KeyUsagePurpose::DigitalSignature,
        KeyUsagePurpose::KeyEncipherment,
    ];

    let server_cert = server_params.signed_by(&server_key, &ca_cert, &ca_key)?;
    let server_cert_pem = server_cert.pem().into_bytes();
    let server_key_pem = server_key.serialize_pem().into_bytes();

    // 3. Drop the CA private key immediately; it is never persisted.
    drop(ca_key);

    // 4. Build iOS .mobileconfig profile wrapping the CA DER certificate.
    let mobileconfig_xml = build_ios_mobileconfig(&ca_cert_der, hostname);

    // 5. Persist files with restrictive permissions.
    write_restricted(&ca_crt_path, &ca_cert_der)?;
    write_restricted(&ca_pem_path, &ca_cert_pem)?;
    write_restricted(&mobileconfig_path, &mobileconfig_xml)?;
    write_restricted(&server_crt_path, &server_cert_pem)?;
    write_restricted(&server_key_path, &server_key_pem)?;

    let meta = CertMeta {
        lan_ip: ip_str,
        hostname: hostname.to_string(),
        cert_version: CERT_VERSION,
        ca_fingerprint_sha256: ca_fingerprint_sha256.clone(),
    };
    write_restricted(&meta_path, serde_json::to_string_pretty(&meta)?.as_bytes())?;

    Ok(TlsMaterial {
        server_cert_pem,
        server_key_pem,
        ca_cert_der,
        ca_fingerprint_sha256,
        mobileconfig_xml,
        ca_cert_path: ca_crt_path,
        mobileconfig_path,
    })
}

fn sha256_colon_hex(der: &[u8]) -> String {
    let digest = Sha256::digest(der);
    digest
        .iter()
        .map(|b| format!("{b:02X}"))
        .collect::<Vec<_>>()
        .join(":")
}

fn build_ios_mobileconfig(ca_der: &[u8], hostname: &str) -> Vec<u8> {
    let b64 = BASE64_STD.encode(ca_der);
    let xml = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>PayloadContent</key>
    <array>
        <dict>
            <key>PayloadCertificateFileName</key>
            <string>hushcast-ca.cer</string>
            <key>PayloadContent</key>
            <data>{b64}</data>
            <key>PayloadDescription</key>
            <string>Local Root CA for Hushcast ({hostname})</string>
            <key>PayloadDisplayName</key>
            <string>Hushcast Local CA ({hostname})</string>
            <key>PayloadIdentifier</key>
            <string>local.hushcast.ca.cert</string>
            <key>PayloadType</key>
            <string>com.apple.security.root</string>
            <key>PayloadUUID</key>
            <string>A4D7B912-3F2A-4D7E-8A1B-112233445566</string>
            <key>PayloadVersion</key>
            <integer>1</integer>
        </dict>
    </array>
    <key>PayloadDescription</key>
    <string>Installs the Hushcast Local Root CA for TLS 1.3 streaming from {hostname}.</string>
    <key>PayloadDisplayName</key>
    <string>Hushcast Local CA</string>
    <key>PayloadIdentifier</key>
    <string>local.hushcast.ca.profile</string>
    <key>PayloadRemovalDisallowed</key>
    <false/>
    <key>PayloadType</key>
    <string>Configuration</string>
    <key>PayloadUUID</key>
    <string>B5E8C023-4A3B-5E8F-9B2C-665544332211</string>
    <key>PayloadVersion</key>
    <integer>1</integer>
</dict>
</plist>
"#
    );
    xml.into_bytes()
}

fn write_restricted(path: &Path, bytes: &[u8]) -> Result<()> {
    std::fs::write(path, bytes)
        .with_context(|| format!("failed to write {}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    #[test]
    fn generates_and_reuses_certs_and_never_writes_ca_key() {
        let dir = std::env::temp_dir().join(format!("hushcast_cert_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let ip = IpAddr::V4(Ipv4Addr::new(192, 168, 1, 42));

        let m1 = ensure_tls_material(&dir, ip, "test-pc").unwrap();
        assert!(!m1.ca_fingerprint_sha256.is_empty());
        assert!(!dir.join("certs").join("ca.key").exists());
        assert!(dir.join("certs").join("hushcast-ca.mobileconfig").exists());

        // Same IP + hostname reuses existing cert
        let m2 = ensure_tls_material(&dir, ip, "test-pc").unwrap();
        assert_eq!(m1.ca_fingerprint_sha256, m2.ca_fingerprint_sha256);

        // Changed IP regenerates chain
        let ip2 = IpAddr::V4(Ipv4Addr::new(192, 168, 1, 99));
        let m3 = ensure_tls_material(&dir, ip2, "test-pc").unwrap();
        assert_ne!(m1.ca_fingerprint_sha256, m3.ca_fingerprint_sha256);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
