//! mDNS/Bonjour advertisement for `hushcast.local`.
//!
//! Registers an `_https._tcp` service whose SRV target is `hushcast.local.`
//! and whose A record points at this PC's LAN address. iOS resolves `.local`
//! names natively, so the pairing QR can use `https://hushcast.local:<port>/`.

use anyhow::{Context, Result};
use mdns_sd::{ServiceDaemon, ServiceInfo};
use std::net::IpAddr;

/// Hostname advertised to iPhones (no trailing dot in the UI).
pub const MDNS_HOSTNAME: &str = "hushcast.local";
/// Fully-qualified hostname used in DNS records.
pub const MDNS_HOSTNAME_FQDN: &str = "hushcast.local.";
const SERVICE_TYPE: &str = "_https._tcp.local.";
const INSTANCE_NAME: &str = "Hushcast";

/// Keeps the mDNS registration alive; dropping it unregisters and stops the daemon.
pub struct MdnsAdvertiser {
    daemon: ServiceDaemon,
    fullname: String,
}

impl MdnsAdvertiser {
    /// Advertise `https://hushcast.local:<port>` pointing at `ip`.
    pub fn start(ip: IpAddr, port: u16) -> Result<Self> {
        let daemon = ServiceDaemon::new().context("failed to start mDNS daemon")?;
        let addr = ip.to_string();
        let properties = [("path", "/"), ("app", "hushcast")];
        let info = ServiceInfo::new(
            SERVICE_TYPE,
            INSTANCE_NAME,
            MDNS_HOSTNAME_FQDN,
            addr.as_str(),
            port,
            &properties[..],
        )
        .context("failed to build mDNS service record")?;
        let fullname = info.get_fullname().to_string();
        daemon
            .register(info)
            .context("failed to register mDNS service")?;
        Ok(Self { daemon, fullname })
    }
}

impl Drop for MdnsAdvertiser {
    fn drop(&mut self) {
        let _ = self.daemon.unregister(&self.fullname);
        let _ = self.daemon.shutdown();
    }
}
