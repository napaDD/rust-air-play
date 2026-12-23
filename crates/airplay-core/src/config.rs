//! Receiver device and display configuration.

use crate::CoreError;

/// Configuration for the advertised AirPlay receiver and display capabilities.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceConfig {
    /// Human-readable device name shown in the iOS Screen Mirroring picker.
    pub name: String,
    /// Six-byte hardware/device MAC address used in mDNS and `/info`.
    pub mac_address: [u8; 6],
    /// TCP port for the RTSP control server (default `7000`).
    pub rtsp_port: u16,
    /// TCP port for the screen mirroring video stream (default `7100`).
    pub mirror_port: u16,
    /// UDP port for the RAOP real-time audio stream (default `7101`).
    pub audio_port: u16,
    /// UDP port for NTP-like timing synchronization (default `7010`).
    pub timing_port: u16,
    /// Advertised display width in pixels (default `1920`).
    pub display_width: u32,
    /// Advertised display height in pixels (default `1080`).
    pub display_height: u32,
    /// Advertised refresh rate in Hz (default `60`).
    pub refresh_rate: u32,
}

impl Default for DeviceConfig {
    fn default() -> Self {
        Self {
            name: String::from("RustPlay PC"),
            mac_address: [0x58, 0x55, 0xCA, 0x1A, 0xE2, 0x88],
            rtsp_port: 7000,
            mirror_port: 7100,
            audio_port: 7101,
            timing_port: 7010,
            display_width: 1920,
            display_height: 1080,
            refresh_rate: 60,
        }
    }
}

impl DeviceConfig {
    /// Formats `mac_address` as colon-separated uppercase hex (`AA:BB:CC:DD:EE:FF`).
    #[must_use]
    pub fn mac_colon_string(&self) -> String {
        let [b0, b1, b2, b3, b4, b5] = self.mac_address;
        format!("{b0:02X}:{b1:02X}:{b2:02X}:{b3:02X}:{b4:02X}:{b5:02X}")
    }

    /// Formats `mac_address` as compact uppercase hex without separators (`AABBCCDDEEFF`).
    #[must_use]
    pub fn mac_compact_string(&self) -> String {
        let [b0, b1, b2, b3, b4, b5] = self.mac_address;
        format!("{b0:02X}{b1:02X}{b2:02X}{b3:02X}{b4:02X}{b5:02X}")
    }

    /// Validates configuration fields before starting network services.
    pub fn validate(&self) -> Result<(), CoreError> {
        if self.name.trim().is_empty() {
            return Err(CoreError::InvalidConfig(String::from(
                "device name must not be empty",
            )));
        }
        if self.rtsp_port == 0
            || self.mirror_port == 0
            || self.audio_port == 0
            || self.timing_port == 0
        {
            return Err(CoreError::InvalidConfig(String::from(
                "network ports must be non-zero",
            )));
        }
        if self.rtsp_port == self.mirror_port {
            return Err(CoreError::InvalidConfig(String::from(
                "rtsp_port and mirror_port must be distinct",
            )));
        }
        if self.audio_port == self.timing_port {
            return Err(CoreError::InvalidConfig(String::from(
                "audio_port and timing_port must be distinct",
            )));
        }
        if self.display_width == 0 || self.display_height == 0 {
            return Err(CoreError::InvalidConfig(String::from(
                "display dimensions must be non-zero",
            )));
        }
        if self.refresh_rate == 0 {
            return Err(CoreError::InvalidConfig(String::from(
                "refresh_rate must be non-zero",
            )));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mac_formatting_uses_uppercase_hex() {
        let cfg = DeviceConfig {
            mac_address: [0x0A, 0x1B, 0x2C, 0x3D, 0x4E, 0x05],
            ..DeviceConfig::default()
        };
        assert_eq!(cfg.mac_colon_string(), "0A:1B:2C:3D:4E:05");
        assert_eq!(cfg.mac_compact_string(), "0A1B2C3D4E05");
    }

    #[test]
    fn validate_accepts_default_config() {
        assert!(DeviceConfig::default().validate().is_ok());
    }

    #[test]
    fn validate_rejects_empty_name() {
        let cfg = DeviceConfig {
            name: String::from("   "),
            ..DeviceConfig::default()
        };
        assert!(matches!(cfg.validate(), Err(CoreError::InvalidConfig(_))));
    }

    #[test]
    fn validate_rejects_zero_port_and_duplicate_tcp_ports() {
        let zero_port = DeviceConfig {
            rtsp_port: 0,
            ..DeviceConfig::default()
        };
        assert!(matches!(
            zero_port.validate(),
            Err(CoreError::InvalidConfig(_))
        ));

        let dup_ports = DeviceConfig {
            rtsp_port: 7000,
            mirror_port: 7000,
            ..DeviceConfig::default()
        };
        assert!(matches!(
            dup_ports.validate(),
            Err(CoreError::InvalidConfig(_))
        ));

        let dup_udp = DeviceConfig {
            audio_port: 7010,
            timing_port: 7010,
            ..DeviceConfig::default()
        };
        assert!(matches!(
            dup_udp.validate(),
            Err(CoreError::InvalidConfig(_))
        ));
    }

    #[test]
    fn validate_rejects_zero_display_dimensions_or_refresh_rate() {
        let zero_dim = DeviceConfig {
            display_width: 0,
            ..DeviceConfig::default()
        };
        assert!(matches!(
            zero_dim.validate(),
            Err(CoreError::InvalidConfig(_))
        ));

        let zero_hz = DeviceConfig {
            refresh_rate: 0,
            ..DeviceConfig::default()
        };
        assert!(matches!(
            zero_hz.validate(),
            Err(CoreError::InvalidConfig(_))
        ));
    }
}
