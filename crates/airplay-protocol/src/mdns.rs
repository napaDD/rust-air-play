//! Pure-Rust mDNS / DNS-SD advertisement for `_airplay._tcp` and `_raop._tcp`.

use std::collections::HashMap;
use std::time::Duration;

use airplay_core::DeviceConfig;
use mdns_sd::{ServiceDaemon, ServiceInfo};
use tracing::{info, warn};

use crate::rtsp::info::AirPlayProfile;
use crate::{IdentityKeyPair, ProtocolError};

const MDNS_STOP_TIMEOUT: Duration = Duration::from_millis(500);

/// Advertises the AirPlay receiver over local multicast DNS without Apple Bonjour.
pub struct MdnsAdvertiser {
    daemon: ServiceDaemon,
    airplay_fullname: String,
    raop_fullname: String,
    stopped: bool,
}

impl MdnsAdvertiser {
    /// Starts the mDNS daemon and registers `_airplay._tcp.local.` and `_raop._tcp.local.`.
    pub fn start(config: &DeviceConfig, identity: &IdentityKeyPair) -> Result<Self, ProtocolError> {
        let daemon = ServiceDaemon::new()
            .map_err(|err| ProtocolError::Mdns(format!("failed to start mDNS daemon: {err}")))?;

        let host_label = sanitize_host_label(&config.name);
        let host_name = format!("{host_label}.local.");
        let pk_hex = identity.public_key_hex();
        let mac_colon = config.mac_colon_string();
        let mac_compact = config.mac_compact_string();

        let airplay_props = HashMap::from([
            (String::from("deviceid"), mac_colon),
            (
                String::from("features"),
                String::from(AirPlayProfile::FEATURES_TXT),
            ),
            (
                String::from("flags"),
                String::from(AirPlayProfile::STATUS_FLAGS_TXT),
            ),
            (String::from("model"), String::from(AirPlayProfile::MODEL)),
            (String::from("pi"), String::from(AirPlayProfile::PI_UUID)),
            (String::from("pk"), pk_hex.clone()),
            (
                String::from("srcvers"),
                String::from(AirPlayProfile::SOURCE_VERSION),
            ),
            (String::from("vv"), String::from(AirPlayProfile::VV_TXT)),
        ]);

        let airplay_info = match ServiceInfo::new(
            "_airplay._tcp.local.",
            &config.name,
            &host_name,
            "",
            config.rtsp_port,
            airplay_props,
        ) {
            Ok(info) => info.enable_addr_auto(),
            Err(err) => {
                let _ = daemon.shutdown();
                return Err(ProtocolError::Mdns(format!(
                    "invalid _airplay._tcp ServiceInfo: {err}"
                )));
            }
        };

        let airplay_fullname = airplay_info.get_fullname().to_owned();
        if let Err(err) = daemon.register(airplay_info) {
            let _ = daemon.shutdown();
            return Err(ProtocolError::Mdns(format!(
                "failed to register _airplay._tcp service: {err}"
            )));
        }

        let raop_instance = format!("{mac_compact}@{}", config.name);
        let raop_props = HashMap::from([
            (String::from("am"), String::from(AirPlayProfile::MODEL)),
            (String::from("ch"), String::from("2")),
            (String::from("cn"), String::from("0,1,2,3")),
            (String::from("da"), String::from("true")),
            (String::from("et"), String::from("0,3,5")),
            (
                String::from("ft"),
                String::from(AirPlayProfile::FEATURES_TXT),
            ),
            (String::from("md"), String::from("0,1,2")),
            (String::from("pk"), pk_hex),
            (
                String::from("sf"),
                String::from(AirPlayProfile::STATUS_FLAGS_TXT),
            ),
            (String::from("sr"), String::from("44100")),
            (String::from("ss"), String::from("16")),
            (String::from("tp"), String::from("UDP")),
            (String::from("vn"), String::from("65537")),
            (
                String::from("vs"),
                String::from(AirPlayProfile::SOURCE_VERSION),
            ),
            (String::from("vv"), String::from(AirPlayProfile::VV_TXT)),
        ]);

        let raop_info = match ServiceInfo::new(
            "_raop._tcp.local.",
            &raop_instance,
            &host_name,
            "",
            config.rtsp_port,
            raop_props,
        ) {
            Ok(info) => info.enable_addr_auto(),
            Err(err) => {
                rollback_registration(&daemon, &airplay_fullname);
                return Err(ProtocolError::Mdns(format!(
                    "invalid _raop._tcp ServiceInfo: {err}"
                )));
            }
        };

        let raop_fullname = raop_info.get_fullname().to_owned();
        if let Err(err) = daemon.register(raop_info) {
            rollback_registration(&daemon, &airplay_fullname);
            return Err(ProtocolError::Mdns(format!(
                "failed to register _raop._tcp service: {err}"
            )));
        }

        info!(
            airplay = %airplay_fullname,
            raop = %raop_fullname,
            port = config.rtsp_port,
            "mDNS services registered"
        );

        Ok(Self {
            daemon,
            airplay_fullname,
            raop_fullname,
            stopped: false,
        })
    }

    /// Unregisters both mDNS services and stops the background daemon.
    pub fn shutdown(mut self) -> Result<(), ProtocolError> {
        self.stop_inner()
    }

    fn stop_inner(&mut self) -> Result<(), ProtocolError> {
        if self.stopped {
            return Ok(());
        }
        self.stopped = true;

        match self.daemon.unregister(&self.airplay_fullname) {
            Ok(rx) => {
                let _ = rx.recv_timeout(MDNS_STOP_TIMEOUT);
            }
            Err(err) => warn!(error = %err, "failed to unregister _airplay._tcp service"),
        }
        match self.daemon.unregister(&self.raop_fullname) {
            Ok(rx) => {
                let _ = rx.recv_timeout(MDNS_STOP_TIMEOUT);
            }
            Err(err) => warn!(error = %err, "failed to unregister _raop._tcp service"),
        }

        let rx = self.daemon.shutdown().map_err(|err| {
            ProtocolError::Mdns(format!("failed to shut down mDNS daemon: {err}"))
        })?;
        let _ = rx.recv_timeout(MDNS_STOP_TIMEOUT);

        info!("mDNS advertiser stopped");
        Ok(())
    }
}

impl Drop for MdnsAdvertiser {
    fn drop(&mut self) {
        if !self.stopped {
            let _ = self.stop_inner();
        }
    }
}

fn rollback_registration(daemon: &ServiceDaemon, airplay_fullname: &str) {
    if let Ok(rx) = daemon.unregister(airplay_fullname) {
        let _ = rx.recv_timeout(MDNS_STOP_TIMEOUT);
    }
    if let Ok(rx) = daemon.shutdown() {
        let _ = rx.recv_timeout(MDNS_STOP_TIMEOUT);
    }
}

fn sanitize_host_label(name: &str) -> String {
    let mut label: String = name
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() {
                ch.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    if label.len() > 63 {
        label.truncate(63);
    }
    let trimmed = label.trim_matches('-');
    if trimmed.is_empty() {
        String::from("rustplay-pc")
    } else {
        trimmed.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_host_label_enforces_rfc1035_63_byte_limit() {
        let long_name = format!("{}---extra", "A".repeat(70));
        let label = sanitize_host_label(&long_name);
        assert!(label.len() <= 63);
        assert!(!label.ends_with('-'));
        assert_eq!(sanitize_host_label("---"), "rustplay-pc");
    }
}
