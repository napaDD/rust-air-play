//! RTSP / HTTP wire-level request parsing and response serialization.

use std::collections::HashMap;

use bytes::{Buf, BytesMut};
use tokio::io::{AsyncRead, AsyncReadExt};

use super::info::AirPlayProfile;
use crate::ProtocolError;

const MAX_RTSP_HEADER_BYTES: usize = 64 * 1024;
const MAX_RTSP_BODY_BYTES: usize = 4 * 1024 * 1024;

/// Parsed RTSP / HTTP request sent by an AirPlay sender.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RtspRequest {
    /// Request method (`OPTIONS`, `GET`, `POST`, `SETUP`, `RECORD`, `TEARDOWN`, etc.).
    pub method: String,
    /// Request target URI or path (`/info`, `/fp-setup`, `rtsp://...`, `*`).
    pub target: String,
    /// Protocol version (`RTSP/1.0` or `HTTP/1.1`).
    pub version: String,
    /// Lowercased header map.
    pub headers: HashMap<String, String>,
    /// Raw request body bytes.
    pub body: Vec<u8>,
}

/// Outgoing RTSP / HTTP response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RtspResponse {
    /// Numeric status code (`200`, `400`, `404`, `501`, etc.).
    pub status_code: u16,
    /// Reason phrase (`OK`, `Not Found`, etc.).
    pub reason: String,
    /// Response headers.
    pub headers: Vec<(String, String)>,
    /// Response body bytes.
    pub body: Vec<u8>,
}

impl RtspResponse {
    /// Creates an empty `200 OK` response.
    #[must_use]
    pub fn ok() -> Self {
        Self {
            status_code: 200,
            reason: String::from("OK"),
            headers: Vec::new(),
            body: Vec::new(),
        }
    }

    /// Creates a response with an arbitrary status code and reason phrase.
    #[must_use]
    pub fn status(status_code: u16, reason: impl Into<String>) -> Self {
        Self {
            status_code,
            reason: reason.into(),
            headers: Vec::new(),
            body: Vec::new(),
        }
    }

    /// Appends a header pair to the response.
    #[must_use]
    pub fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }

    /// Sets the `Content-Type` header and response body.
    #[must_use]
    pub fn with_body(mut self, content_type: impl Into<String>, body: Vec<u8>) -> Self {
        self.headers
            .push((String::from("Content-Type"), content_type.into()));
        self.body = body;
        self
    }

    /// Serializes the response to wire bytes, echoing the protocol version and `CSeq` if present.
    #[must_use]
    pub fn to_bytes(&self, version: &str, cseq: Option<&str>) -> Vec<u8> {
        let trimmed_version = version.trim();
        let proto = if trimmed_version.is_empty()
            || trimmed_version.bytes().any(|b| b == b'\r' || b == b'\n')
        {
            "RTSP/1.0"
        } else {
            trimmed_version
        };

        let mut out = Vec::with_capacity(256 + self.body.len());
        let status_line = format!("{proto} {} {}\r\n", self.status_code, self.reason);
        out.extend_from_slice(status_line.as_bytes());
        out.extend_from_slice(format!("Server: {}\r\n", AirPlayProfile::SERVER_HEADER).as_bytes());

        if let Some(seq) = cseq {
            let clean_seq: String = seq.chars().filter(|&c| c != '\r' && c != '\n').collect();
            if !clean_seq.is_empty() {
                out.extend_from_slice(format!("CSeq: {clean_seq}\r\n").as_bytes());
            }
        }

        for (name, value) in &self.headers {
            out.extend_from_slice(format!("{name}: {value}\r\n").as_bytes());
        }

        out.extend_from_slice(format!("Content-Length: {}\r\n\r\n", self.body.len()).as_bytes());
        out.extend_from_slice(&self.body);
        out
    }
}

/// Reads a single RTSP/HTTP request from `reader` using `buf` for framing across messages.
pub async fn read_rtsp_request<R: AsyncRead + Unpin>(
    reader: &mut R,
    buf: &mut BytesMut,
) -> Result<Option<RtspRequest>, ProtocolError> {
    let mut scan_from = 0usize;
    let header_end = loop {
        if let Some(rel) = find_header_terminator(&buf[scan_from..]) {
            let pos = scan_from + rel;
            if pos > MAX_RTSP_HEADER_BYTES {
                return Err(ProtocolError::InvalidRtsp(String::from(
                    "RTSP header block exceeded 64 KiB limit",
                )));
            }
            break pos;
        }
        if buf.len() > MAX_RTSP_HEADER_BYTES {
            return Err(ProtocolError::InvalidRtsp(String::from(
                "RTSP header block exceeded 64 KiB limit",
            )));
        }
        scan_from = buf.len().saturating_sub(3);

        let n = reader.read_buf(buf).await?;
        if n == 0 {
            if buf.is_empty() {
                return Ok(None);
            }
            return Err(ProtocolError::InvalidRtsp(String::from(
                "unexpected EOF while reading RTSP headers",
            )));
        }
    };

    let header_bytes = buf.split_to(header_end);
    buf.advance(4); // consume "\r\n\r\n"

    let header_text = std::str::from_utf8(&header_bytes)
        .map_err(|err| ProtocolError::InvalidRtsp(format!("non-UTF8 RTSP headers: {err}")))?;

    let mut lines = header_text.split("\r\n");
    let request_line = lines
        .next()
        .ok_or_else(|| ProtocolError::InvalidRtsp(String::from("missing RTSP request line")))?;

    let mut parts = request_line.split_whitespace();
    let method = parts
        .next()
        .ok_or_else(|| ProtocolError::InvalidRtsp(String::from("missing RTSP method")))?
        .to_owned();
    let target = parts
        .next()
        .ok_or_else(|| ProtocolError::InvalidRtsp(String::from("missing RTSP target")))?
        .to_owned();
    let version = parts
        .next()
        .ok_or_else(|| ProtocolError::InvalidRtsp(String::from("missing RTSP version")))?
        .to_owned();

    let mut headers = HashMap::new();
    for line in lines {
        if line.is_empty() {
            continue;
        }
        let Some((name, value)) = line.split_once(':') else {
            return Err(ProtocolError::InvalidRtsp(format!(
                "malformed RTSP header line: {line}"
            )));
        };
        headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_owned());
    }

    let content_length = match headers.get("content-length") {
        Some(raw) => raw.parse::<usize>().map_err(|err| {
            ProtocolError::InvalidRtsp(format!("invalid Content-Length '{raw}': {err}"))
        })?,
        None => 0,
    };

    if content_length > MAX_RTSP_BODY_BYTES {
        return Err(ProtocolError::InvalidRtsp(format!(
            "RTSP body too large: {content_length} bytes"
        )));
    }

    while buf.len() < content_length {
        let n = reader.read_buf(buf).await?;
        if n == 0 {
            return Err(ProtocolError::InvalidRtsp(String::from(
                "unexpected EOF while reading RTSP body",
            )));
        }
    }

    let body = buf.split_to(content_length).to_vec();

    Ok(Some(RtspRequest {
        method,
        target,
        version,
        headers,
        body,
    }))
}

fn find_header_terminator(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|window| window == b"\r\n\r\n")
}

pub(crate) fn extract_path(target: &str) -> &str {
    if target == "*" {
        return "*";
    }
    let without_scheme = target
        .strip_prefix("rtsp://")
        .or_else(|| target.strip_prefix("http://"));
    let path = if let Some(rest) = without_scheme {
        if let Some(idx) = rest.find('/') {
            &rest[idx..]
        } else {
            "/"
        }
    } else {
        target
    };
    path.split('?').next().unwrap_or(path)
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;

    #[tokio::test]
    async fn read_rtsp_request_parses_headers_and_body() {
        let raw =
            b"POST /pair-verify RTSP/1.0\r\nCSeq: 3\r\nContent-Length: 4\r\n\r\n\x01\x00\x00\x00";
        let mut cursor = Cursor::new(&raw[..]);
        let mut buf = BytesMut::new();

        let req = read_rtsp_request(&mut cursor, &mut buf)
            .await
            .expect("parse succeeds")
            .expect("some request");

        assert_eq!(req.method, "POST");
        assert_eq!(req.target, "/pair-verify");
        assert_eq!(req.headers.get("cseq").map(String::as_str), Some("3"));
        assert_eq!(req.body, vec![1, 0, 0, 0]);

        let eof = read_rtsp_request(&mut cursor, &mut buf)
            .await
            .expect("clean EOF");
        assert!(eof.is_none());
    }

    #[test]
    fn response_serialization_echoes_cseq_and_length() {
        let resp = RtspResponse::ok()
            .with_header("Public", "OPTIONS, SETUP")
            .with_body("text/plain", b"hi".to_vec());
        let bytes = resp.to_bytes("RTSP/1.0", Some("7\r\nInjected: bad"));
        let text = String::from_utf8(bytes).expect("utf8");
        assert!(text.starts_with("RTSP/1.0 200 OK\r\n"));
        assert!(text.contains("CSeq: 7Injected: bad\r\n"));
        assert!(text.contains("Content-Length: 2\r\n\r\nhi"));
    }

    #[test]
    fn extract_path_handles_schemes_and_queries() {
        assert_eq!(extract_path("*"), "*");
        assert_eq!(extract_path("rtsp://192.168.1.5/1234?foo=bar"), "/1234");
        assert_eq!(extract_path("http://host/info?x=1"), "/info");
        assert_eq!(extract_path("/fp-setup"), "/fp-setup");
    }
}
