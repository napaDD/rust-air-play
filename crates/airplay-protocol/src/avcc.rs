//! AirPlay 128-byte mirror packet header parsing and AVCC-to-Annex-B NAL unit conversion.

use crate::ProtocolError;

/// Fixed byte length of the AirPlay screen mirroring packet header.
pub const MIRROR_HEADER_LEN: usize = 128;

/// Four-byte Annex-B NAL unit start code.
const ANNEX_B_START_CODE: [u8; 4] = [0x00, 0x00, 0x00, 0x01];

/// Payload type encoded in bytes `4..6` of a mirror packet header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MirrorPayloadType {
    /// Encrypted H.264/HEVC video frame (`0`).
    VideoFrame,
    /// AVCC/HVCC codec configuration record (`1`).
    CodecConfig,
    /// Keep-alive / heartbeat packet (`2`).
    Heartbeat,
    /// Sender streaming report (`5`).
    StreamingReport,
    /// Any other payload type value.
    Unknown(u16),
}

impl From<u16> for MirrorPayloadType {
    fn from(value: u16) -> Self {
        match value & 0x00FF {
            0 => Self::VideoFrame,
            1 => Self::CodecConfig,
            2 => Self::Heartbeat,
            5 => Self::StreamingReport,
            _ => Self::Unknown(value),
        }
    }
}

/// Parsed fields from the 128-byte AirPlay screen mirroring packet header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MirrorPacketHeader {
    /// Length in bytes of the payload immediately following this header.
    pub payload_size: u32,
    /// Payload classification.
    pub payload_type: MirrorPayloadType,
    /// NTP-like sender timestamp (`bytes[8..16]`).
    pub ntp_timestamp: u64,
    /// Advertised video width in pixels, if present and positive.
    pub width: Option<u32>,
    /// Advertised video height in pixels, if present and positive.
    pub height: Option<u32>,
}

impl MirrorPacketHeader {
    /// Parses a 128-byte mirror packet header.
    pub fn parse(bytes: &[u8]) -> Result<Self, ProtocolError> {
        if bytes.len() < MIRROR_HEADER_LEN {
            return Err(ProtocolError::InvalidPacket(format!(
                "mirror header too short: expected {MIRROR_HEADER_LEN} bytes, got {}",
                bytes.len()
            )));
        }

        let payload_size = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        let raw_type = u16::from_le_bytes([bytes[4], bytes[5]]);
        let ntp_timestamp = u64::from_le_bytes([
            bytes[8], bytes[9], bytes[10], bytes[11], bytes[12], bytes[13], bytes[14], bytes[15],
        ]);

        let width = parse_positive_dimension(&bytes[16..20]);
        let height = parse_positive_dimension(&bytes[20..24]);

        Ok(Self {
            payload_size,
            payload_type: MirrorPayloadType::from(raw_type),
            ntp_timestamp,
            width,
            height,
        })
    }
}

fn parse_positive_dimension(slice: &[u8]) -> Option<u32> {
    let raw = f32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]);
    if raw.is_finite() && raw > 0.0 && raw <= u32::MAX as f32 {
        let rounded = raw.round() as u32;
        (rounded > 0).then_some(rounded)
    } else {
        None
    }
}

/// Extracted AVCC decoder configuration ready for Annex-B stream injection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AvccConfig {
    /// Byte width of each NAL unit length prefix in incoming video frames (1..=4).
    pub nal_length_size: usize,
    /// Concatenated SPS and PPS NAL units prefixed with `00 00 00 01`.
    pub annex_b_headers: Vec<u8>,
}

/// Parses an ISO/IEC 14496-15 `AVCDecoderConfigurationRecord` into Annex-B SPS/PPS headers.
pub fn parse_avcc_config(avcc: &[u8]) -> Result<AvccConfig, ProtocolError> {
    if avcc.len() < 7 {
        return Err(ProtocolError::InvalidPacket(format!(
            "AVCC config too short: {} bytes",
            avcc.len()
        )));
    }
    if avcc[0] != 1 {
        return Err(ProtocolError::InvalidPacket(format!(
            "unsupported AVCC configurationVersion: {}",
            avcc[0]
        )));
    }

    let nal_length_size = usize::from(avcc[4] & 0x03) + 1;
    let num_sps = usize::from(avcc[5] & 0x1F);
    let mut offset = 6usize;
    let mut annex_b_headers = Vec::new();

    for _ in 0..num_sps {
        let nal = read_u16_prefixed_nal(avcc, &mut offset, "SPS")?;
        annex_b_headers.extend_from_slice(&ANNEX_B_START_CODE);
        annex_b_headers.extend_from_slice(nal);
    }

    if offset >= avcc.len() {
        return Err(ProtocolError::InvalidPacket(String::from(
            "AVCC config truncated before PPS count",
        )));
    }
    let num_pps = usize::from(avcc[offset]);
    offset += 1;

    for _ in 0..num_pps {
        let nal = read_u16_prefixed_nal(avcc, &mut offset, "PPS")?;
        annex_b_headers.extend_from_slice(&ANNEX_B_START_CODE);
        annex_b_headers.extend_from_slice(nal);
    }

    Ok(AvccConfig {
        nal_length_size,
        annex_b_headers,
    })
}

fn read_u16_prefixed_nal<'a>(
    buf: &'a [u8],
    offset: &mut usize,
    kind: &str,
) -> Result<&'a [u8], ProtocolError> {
    let len_end = offset
        .checked_add(2)
        .filter(|&end| end <= buf.len())
        .ok_or_else(|| {
            ProtocolError::InvalidPacket(format!("AVCC config truncated reading {kind} length"))
        })?;
    let nal_len = usize::from(u16::from_be_bytes([buf[*offset], buf[*offset + 1]]));
    *offset = len_end;

    let nal_end = offset
        .checked_add(nal_len)
        .filter(|&end| end <= buf.len())
        .ok_or_else(|| {
            ProtocolError::InvalidPacket(format!(
                "AVCC {kind} NAL length {nal_len} exceeds remaining buffer"
            ))
        })?;
    let nal = &buf[*offset..nal_end];
    *offset = nal_end;
    Ok(nal)
}

/// Converts an AVCC length-prefixed video frame payload into an Annex-B byte stream.
pub fn avcc_frame_to_annex_b(
    frame: &[u8],
    nal_length_size: usize,
) -> Result<Vec<u8>, ProtocolError> {
    if !(1..=4).contains(&nal_length_size) {
        return Err(ProtocolError::InvalidPacket(format!(
            "invalid NAL length size {nal_length_size}, expected 1..=4"
        )));
    }

    let mut out = Vec::with_capacity(frame.len() + 16);
    let mut offset = 0usize;

    while offset < frame.len() {
        let len_end = offset
            .checked_add(nal_length_size)
            .filter(|&end| end <= frame.len())
            .ok_or_else(|| {
                ProtocolError::InvalidPacket(String::from(
                    "truncated NAL length prefix in AVCC frame",
                ))
            })?;

        let mut nal_len = 0usize;
        for &byte in &frame[offset..len_end] {
            nal_len = (nal_len << 8) | usize::from(byte);
        }
        offset = len_end;

        let nal_end = offset
            .checked_add(nal_len)
            .filter(|&end| end <= frame.len())
            .ok_or_else(|| {
                ProtocolError::InvalidPacket(format!(
                    "AVCC NAL length {nal_len} exceeds frame boundary"
                ))
            })?;

        out.extend_from_slice(&ANNEX_B_START_CODE);
        out.extend_from_slice(&frame[offset..nal_end]);
        offset = nal_end;
    }

    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_header_extracts_fields_and_dimensions() {
        let mut raw = [0u8; MIRROR_HEADER_LEN];
        raw[0..4].copy_from_slice(&4096u32.to_le_bytes());
        raw[4..6].copy_from_slice(&1u16.to_le_bytes());
        raw[8..16].copy_from_slice(&0x1122_3344_5566_7788u64.to_le_bytes());
        raw[16..20].copy_from_slice(&1920.0f32.to_le_bytes());
        raw[20..24].copy_from_slice(&1080.0f32.to_le_bytes());

        let header = MirrorPacketHeader::parse(&raw).expect("valid 128-byte header");
        assert_eq!(header.payload_size, 4096);
        assert_eq!(header.payload_type, MirrorPayloadType::CodecConfig);
        assert_eq!(header.ntp_timestamp, 0x1122_3344_5566_7788);
        assert_eq!(header.width, Some(1920));
        assert_eq!(header.height, Some(1080));
    }

    #[test]
    fn parse_header_rejects_short_buffer() {
        let short = [0u8; 64];
        let err = MirrorPacketHeader::parse(&short).unwrap_err();
        assert!(matches!(err, ProtocolError::InvalidPacket(_)));
    }

    #[test]
    fn payload_type_masks_high_flags_byte() {
        assert_eq!(MirrorPayloadType::from(0), MirrorPayloadType::VideoFrame);
        assert_eq!(MirrorPayloadType::from(4096), MirrorPayloadType::VideoFrame);
        assert_eq!(
            MirrorPayloadType::from(0x2000),
            MirrorPayloadType::VideoFrame
        );
        assert_eq!(MirrorPayloadType::from(1), MirrorPayloadType::CodecConfig);
        assert_eq!(
            MirrorPayloadType::from(0x1001),
            MirrorPayloadType::CodecConfig
        );
        assert_eq!(
            MirrorPayloadType::from(0x1002),
            MirrorPayloadType::Heartbeat
        );
    }

    #[test]
    fn parse_positive_dimension_rejects_sub_half_pixel() {
        let tiny = 0.1f32.to_le_bytes();
        assert_eq!(parse_positive_dimension(&tiny), None);
    }

    #[test]
    fn parse_avcc_config_extracts_sps_and_pps() {
        let sps = [0x67, 0x64, 0x00, 0x28];
        let pps = [0x68, 0xEE, 0x3C, 0x80];
        let mut record = vec![
            0x01, 0x64, 0x00, 0x28,
            0xFF, // version=1, profile/compat/level, lengthSizeMinusOne=3 (4 bytes)
            0xE1, // numOfSequenceParameterSets = 1
        ];
        record.extend_from_slice(&(sps.len() as u16).to_be_bytes());
        record.extend_from_slice(&sps);
        record.push(1); // numOfPictureParameterSets = 1
        record.extend_from_slice(&(pps.len() as u16).to_be_bytes());
        record.extend_from_slice(&pps);

        let cfg = parse_avcc_config(&record).expect("valid AVCC record");
        assert_eq!(cfg.nal_length_size, 4);
        assert_eq!(
            cfg.annex_b_headers,
            vec![
                0x00, 0x00, 0x00, 0x01, 0x67, 0x64, 0x00, 0x28, // SPS
                0x00, 0x00, 0x00, 0x01, 0x68, 0xEE, 0x3C, 0x80, // PPS
            ]
        );
    }

    #[test]
    fn avcc_frame_to_annex_b_converts_multiple_nals() {
        let nal1 = [0x65, 0x88, 0x84];
        let nal2 = [0x06, 0x05];
        let mut frame = Vec::new();
        frame.extend_from_slice(&(nal1.len() as u32).to_be_bytes());
        frame.extend_from_slice(&nal1);
        frame.extend_from_slice(&(nal2.len() as u32).to_be_bytes());
        frame.extend_from_slice(&nal2);

        let annex_b = avcc_frame_to_annex_b(&frame, 4).expect("valid AVCC frame");
        assert_eq!(
            annex_b,
            vec![
                0x00, 0x00, 0x00, 0x01, 0x65, 0x88, 0x84, // NAL 1
                0x00, 0x00, 0x00, 0x01, 0x06, 0x05, // NAL 2
            ]
        );
    }

    #[test]
    fn avcc_frame_to_annex_b_rejects_truncated_nal() {
        let mut frame = Vec::new();
        frame.extend_from_slice(&10u32.to_be_bytes());
        frame.extend_from_slice(&[0x65, 0x01]);

        let err = avcc_frame_to_annex_b(&frame, 4).unwrap_err();
        assert!(matches!(err, ProtocolError::InvalidPacket(_)));
    }
}
