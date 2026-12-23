//! Shared AirPlay receiver profile constants and `/info` binary plist builder.

use std::io::Cursor;

use airplay_core::DeviceConfig;
use plist::{Dictionary, Value};

use crate::ProtocolError;
use crate::crypto::IdentityKeyPair;

/// Canonical AirPlay device capabilities shared between mDNS advertisement and RTSP `/info`.
pub(crate) struct AirPlayProfile;

impl AirPlayProfile {
    pub(crate) const MODEL: &'static str = "AppleTV3,2";
    pub(crate) const SOURCE_VERSION: &'static str = "220.68";
    pub(crate) const SERVER_HEADER: &'static str = "AirTunes/220.68";
    pub(crate) const PI_UUID: &'static str = "b08f5a79-db29-4384-b456-a4784d9e6055";
    pub(crate) const DISPLAY_UUID: &'static str = "e0ff8a27-6738-3d56-8a16-cc53aacee925";
    pub(crate) const FEATURES_U64: u64 = 0x001E_5A7F_FFF7;
    pub(crate) const FEATURES_TXT: &'static str = "0x5A7FFFF7,0x1E";
    pub(crate) const STATUS_FLAGS: u64 = 4;
    pub(crate) const STATUS_FLAGS_TXT: &'static str = "0x4";
    pub(crate) const VV: u64 = 2;
    pub(crate) const VV_TXT: &'static str = "2";
}

/// Builds the binary plist payload returned by `GET /info`.
pub fn build_info_plist(
    config: &DeviceConfig,
    identity: &IdentityKeyPair,
) -> Result<Vec<u8>, ProtocolError> {
    let mac = config.mac_colon_string();

    let mut display = Dictionary::new();
    display.insert(String::from("features"), Value::Integer(14u64.into()));
    display.insert(
        String::from("widthPixels"),
        Value::Integer(config.display_width.into()),
    );
    display.insert(
        String::from("heightPixels"),
        Value::Integer(config.display_height.into()),
    );
    display.insert(
        String::from("refreshRate"),
        Value::Real(1.0 / f64::from(config.refresh_rate)),
    );
    display.insert(
        String::from("maxFPS"),
        Value::Integer(config.refresh_rate.into()),
    );
    display.insert(String::from("overscanned"), Value::Boolean(false));
    display.insert(String::from("rotation"), Value::Boolean(true));
    display.insert(
        String::from("uuid"),
        Value::String(String::from(AirPlayProfile::DISPLAY_UUID)),
    );

    let mut root = Dictionary::new();
    root.insert(String::from("deviceid"), Value::String(mac.clone()));
    root.insert(String::from("deviceID"), Value::String(mac.clone()));
    root.insert(String::from("macAddress"), Value::String(mac));
    root.insert(
        String::from("pi"),
        Value::String(String::from(AirPlayProfile::PI_UUID)),
    );
    root.insert(
        String::from("features"),
        Value::Integer(AirPlayProfile::FEATURES_U64.into()),
    );
    root.insert(
        String::from("model"),
        Value::String(String::from(AirPlayProfile::MODEL)),
    );
    root.insert(String::from("name"), Value::String(config.name.clone()));
    root.insert(
        String::from("pk"),
        Value::Data(identity.public_key_bytes().to_vec()),
    );
    root.insert(
        String::from("protocolVersion"),
        Value::String(String::from("1.1")),
    );
    root.insert(
        String::from("sourceVersion"),
        Value::String(String::from(AirPlayProfile::SOURCE_VERSION)),
    );
    root.insert(
        String::from("statusFlags"),
        Value::Integer(AirPlayProfile::STATUS_FLAGS.into()),
    );
    root.insert(
        String::from("vv"),
        Value::Integer(AirPlayProfile::VV.into()),
    );
    root.insert(String::from("keepAliveLowPower"), Value::Boolean(true));
    root.insert(
        String::from("keepAliveSendStatsAsBody"),
        Value::Boolean(true),
    );
    root.insert(
        String::from("displays"),
        Value::Array(vec![Value::Dictionary(display)]),
    );

    encode_binary_plist(&Value::Dictionary(root))
}

pub(crate) fn encode_binary_plist(value: &Value) -> Result<Vec<u8>, ProtocolError> {
    let mut buf = Cursor::new(Vec::new());
    value.to_writer_binary(&mut buf)?;
    Ok(buf.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_info_plist_contains_expected_fields() {
        let cfg = DeviceConfig::default();
        let identity = IdentityKeyPair::generate();
        let bytes = build_info_plist(&cfg, &identity).expect("plist encoding");

        let parsed = plist::from_bytes::<Dictionary>(&bytes).expect("valid binary plist");
        assert_eq!(
            parsed.get("name").and_then(Value::as_string),
            Some("RustPlay PC")
        );
        assert_eq!(
            parsed.get("deviceID").and_then(Value::as_string),
            Some("58:55:CA:1A:E2:88")
        );
        let displays = parsed
            .get("displays")
            .and_then(Value::as_array)
            .expect("displays array");
        assert_eq!(displays.len(), 1);
        assert_eq!(
            displays[0]
                .as_dictionary()
                .and_then(|d| d.get("features"))
                .and_then(Value::as_unsigned_integer),
            Some(14)
        );
    }
}
