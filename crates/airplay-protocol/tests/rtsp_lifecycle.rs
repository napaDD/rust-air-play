//! Integration tests for RTSP session lifecycle, selective TEARDOWN, reconnects, and cleanup.

use std::io::Cursor;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use aes::Aes128;
use airplay_core::{
    AudioPacket, CoreError, DeviceConfig, MediaSink, SessionEvent, VideoPacket, VolumeControl,
};
use airplay_protocol::{IdentityKeyPair, RtspServer};
use ctr::cipher::{KeyIvInit, StreamCipher};
use ed25519_dalek::{Signer, SigningKey};
use plist::{Dictionary, Value};
use rand::rngs::OsRng;
use sha2::{Digest, Sha512};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::watch;
use x25519_dalek::{EphemeralSecret, PublicKey as X25519PublicKey};

type Aes128Ctr = ctr::Ctr128BE<Aes128>;

#[derive(Default)]
struct RecordingSink {
    events: Mutex<Vec<SessionEvent>>,
}

impl MediaSink for RecordingSink {
    fn on_video(&self, _packet: VideoPacket) -> Result<(), CoreError> {
        Ok(())
    }

    fn on_audio(&self, _packet: AudioPacket) -> Result<(), CoreError> {
        Ok(())
    }

    fn on_event(&self, event: SessionEvent) -> Result<(), CoreError> {
        self.events.lock().expect("lock").push(event);
        Ok(())
    }
}

fn free_tcp_port() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind ephemeral tcp");
    listener.local_addr().expect("local addr").port()
}

fn free_udp_port() -> u16 {
    let sock = std::net::UdpSocket::bind("127.0.0.1:0").expect("bind ephemeral udp");
    sock.local_addr().expect("local addr").port()
}

fn test_config() -> DeviceConfig {
    DeviceConfig {
        name: String::from("TestAirPlay"),
        rtsp_port: 0,
        mirror_port: free_tcp_port(),
        audio_port: free_udp_port(),
        timing_port: free_udp_port(),
        ..DeviceConfig::default()
    }
}

async fn send_rtsp(
    stream: &mut TcpStream,
    method: &str,
    target: &str,
    cseq: u32,
    body: &[u8],
) -> (u16, Vec<u8>) {
    let req = format!(
        "{method} {target} RTSP/1.0\r\nCSeq: {cseq}\r\nContent-Length: {}\r\n\r\n",
        body.len()
    );
    stream.write_all(req.as_bytes()).await.expect("write hdr");
    if !body.is_empty() {
        stream.write_all(body).await.expect("write body");
    }

    let mut buf = Vec::new();
    let header_end = loop {
        let mut tmp = [0u8; 1024];
        let n = stream.read(&mut tmp).await.expect("read resp");
        assert!(n > 0, "unexpected EOF reading RTSP response");
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
    };

    let header_text = std::str::from_utf8(&buf[..header_end]).expect("utf8 headers");
    let mut lines = header_text.split("\r\n");
    let status_line = lines.next().expect("status line");
    let status_code: u16 = status_line
        .split_whitespace()
        .nth(1)
        .expect("status code")
        .parse()
        .expect("numeric status");

    let mut content_length = 0usize;
    for line in lines {
        if let Some((k, v)) = line.split_once(':')
            && k.trim().eq_ignore_ascii_case("content-length")
        {
            content_length = v.trim().parse().expect("content-length");
        }
    }

    let body_start = header_end + 4;
    while buf.len() < body_start + content_length {
        let mut tmp = [0u8; 1024];
        let n = stream.read(&mut tmp).await.expect("read resp body");
        assert!(n > 0, "unexpected EOF reading RTSP body");
        buf.extend_from_slice(&tmp[..n]);
    }

    (
        status_code,
        buf[body_start..body_start + content_length].to_vec(),
    )
}

fn encode_plist(dict: Dictionary) -> Vec<u8> {
    let mut cur = Cursor::new(Vec::new());
    Value::Dictionary(dict)
        .to_writer_binary(&mut cur)
        .expect("encode plist");
    cur.into_inner()
}

fn derive_pv_key(label: &[u8], shared: &[u8]) -> [u8; 16] {
    let mut h = Sha512::new();
    h.update(label);
    h.update(shared);
    let d = h.finalize();
    let mut out = [0u8; 16];
    out.copy_from_slice(&d[..16]);
    out
}

async fn perform_pair_verify(stream: &mut TcpStream, cseq: &mut u32) {
    let client_ed = SigningKey::generate(&mut OsRng);
    let client_ecdh_secret = EphemeralSecret::random_from_rng(OsRng);
    let client_ecdh_pub = X25519PublicKey::from(&client_ecdh_secret);

    let mut m1 = Vec::with_capacity(68);
    m1.extend_from_slice(&[1, 0, 0, 0]);
    m1.extend_from_slice(client_ecdh_pub.as_bytes());
    m1.extend_from_slice(client_ed.verifying_key().as_bytes());

    *cseq += 1;
    let (code, m1_resp) = send_rtsp(stream, "POST", "/pair-verify", *cseq, &m1).await;
    assert_eq!(code, 200);
    assert_eq!(m1_resp.len(), 96);

    let mut server_ecdh_bytes = [0u8; 32];
    server_ecdh_bytes.copy_from_slice(&m1_resp[..32]);
    let shared = client_ecdh_secret.diffie_hellman(&X25519PublicKey::from(server_ecdh_bytes));
    let key = derive_pv_key(b"Pair-Verify-AES-Key", shared.as_bytes());
    let iv = derive_pv_key(b"Pair-Verify-AES-IV", shared.as_bytes());
    let mut cipher = Aes128Ctr::new_from_slices(&key, &iv).expect("ctr");
    let mut dummy = [0u8; 64];
    cipher.apply_keystream(&mut dummy);

    let mut client_signed = [0u8; 64];
    client_signed[..32].copy_from_slice(client_ecdh_pub.as_bytes());
    client_signed[32..].copy_from_slice(&server_ecdh_bytes);
    let mut sig = client_ed.sign(&client_signed).to_bytes();
    cipher.apply_keystream(&mut sig);

    let mut m2 = Vec::with_capacity(68);
    m2.extend_from_slice(&[0, 0, 0, 0]);
    m2.extend_from_slice(&sig);

    *cseq += 1;
    let (code2, _) = send_rtsp(stream, "POST", "/pair-verify", *cseq, &m2).await;
    assert_eq!(code2, 200);
}

#[tokio::test]
async fn full_rtsp_lifecycle_selective_teardown_and_reconnect_no_addr_in_use() {
    let cfg = test_config();
    let mirror_port = cfg.mirror_port;
    let identity = IdentityKeyPair::generate();
    let sink = Arc::new(RecordingSink::default());
    let server = RtspServer::bind(cfg, identity, Arc::clone(&sink) as Arc<dyn MediaSink>, None)
        .await
        .expect("bind rtsp");
    let rtsp_port = server.local_port().expect("rtsp port");

    let (tx, rx) = watch::channel(false);
    let server_task = tokio::spawn(async move { server.run(rx).await });

    let mut client = TcpStream::connect(SocketAddr::from(([127, 0, 0, 1], rtsp_port)))
        .await
        .expect("connect");
    let mut cseq = 0u32;

    cseq += 1;
    let (code, info_body) = send_rtsp(&mut client, "GET", "/info", cseq, &[]).await;
    assert_eq!(code, 200);
    assert!(!info_body.is_empty());

    cseq += 1;
    let (code, pk) = send_rtsp(&mut client, "POST", "/pair-setup", cseq, &[]).await;
    assert_eq!(code, 200);
    assert_eq!(pk.len(), 32);

    perform_pair_verify(&mut client, &mut cseq).await;

    // SETUP #1 (event + timing)
    cseq += 1;
    let mut setup1 = Dictionary::new();
    setup1.insert(
        String::from("deviceID"),
        Value::String(String::from("AA:BB:CC:DD:EE:FF")),
    );
    let (code, _) = send_rtsp(
        &mut client,
        "SETUP",
        "rtsp://127.0.0.1/1",
        cseq,
        &encode_plist(setup1),
    )
    .await;
    assert_eq!(code, 200);

    // SETUP #2 (audio 96 + mirror 110)
    cseq += 1;
    let mut audio_s = Dictionary::new();
    audio_s.insert(String::from("type"), Value::Integer(96.into()));
    let mut mirror_s = Dictionary::new();
    mirror_s.insert(String::from("type"), Value::Integer(110.into()));
    let mut setup2 = Dictionary::new();
    setup2.insert(
        String::from("streams"),
        Value::Array(vec![
            Value::Dictionary(audio_s),
            Value::Dictionary(mirror_s),
        ]),
    );
    let (code, _) = send_rtsp(
        &mut client,
        "SETUP",
        "rtsp://127.0.0.1/1",
        cseq,
        &encode_plist(setup2),
    )
    .await;
    assert_eq!(code, 200);

    // Probe /info on a separate RTSP connection while active session runs: must not emit Disconnected.
    {
        let mut probe = TcpStream::connect(SocketAddr::from(([127, 0, 0, 1], rtsp_port)))
            .await
            .expect("probe connect");
        let (probe_code, _) = send_rtsp(&mut probe, "GET", "/info", 1, &[]).await;
        assert_eq!(probe_code, 200);
    }
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(
        !sink
            .events
            .lock()
            .expect("lock")
            .iter()
            .any(|e| matches!(e, SessionEvent::Disconnected)),
        "transient /info probe must not emit Disconnected"
    );

    // Selective TEARDOWN of audio (96) only -> mirror stream stays bound and accepts TCP.
    cseq += 1;
    let mut td_audio = Dictionary::new();
    td_audio.insert(String::from("type"), Value::Integer(96.into()));
    let mut td = Dictionary::new();
    td.insert(
        String::from("streams"),
        Value::Array(vec![Value::Dictionary(td_audio)]),
    );
    let (code, _) = send_rtsp(
        &mut client,
        "TEARDOWN",
        "rtsp://127.0.0.1/1",
        cseq,
        &encode_plist(td),
    )
    .await;
    assert_eq!(code, 200);

    let mirror_conn = TcpStream::connect(SocketAddr::from(([127, 0, 0, 1], mirror_port))).await;
    assert!(
        mirror_conn.is_ok(),
        "mirror stream must remain alive after audio-only TEARDOWN"
    );
    drop(mirror_conn);

    // Full TEARDOWN followed by immediate reconnect on the same fixed ports (no AddrInUse).
    cseq += 1;
    let (code, _) = send_rtsp(&mut client, "TEARDOWN", "rtsp://127.0.0.1/1", cseq, &[]).await;
    assert_eq!(code, 200);

    let mut s_retry = Dictionary::new();
    s_retry.insert(String::from("type"), Value::Integer(110.into()));
    let mut setup_retry = Dictionary::new();
    setup_retry.insert(
        String::from("streams"),
        Value::Array(vec![Value::Dictionary(s_retry)]),
    );
    cseq += 1;
    let (code, _) = send_rtsp(
        &mut client,
        "SETUP",
        "rtsp://127.0.0.1/1",
        cseq,
        &encode_plist(setup_retry),
    )
    .await;
    assert_eq!(code, 200);

    // Abrupt disconnect (drop socket without TEARDOWN) must emit SessionEvent::Disconnected.
    drop(client);
    for _ in 0..30 {
        if sink
            .events
            .lock()
            .expect("lock")
            .iter()
            .any(|e| matches!(e, SessionEvent::Disconnected))
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        sink.events
            .lock()
            .expect("lock")
            .iter()
            .any(|e| matches!(e, SessionEvent::Disconnected))
    );

    let _ = tx.send(true);
    server_task.await.expect("join").expect("clean server exit");
}

#[tokio::test]
async fn malformed_rtsp_after_setup_still_triggers_disconnected_cleanup() {
    let cfg = test_config();
    let identity = IdentityKeyPair::generate();
    let sink = Arc::new(RecordingSink::default());
    let server = RtspServer::bind(cfg, identity, Arc::clone(&sink) as Arc<dyn MediaSink>, None)
        .await
        .expect("bind rtsp");
    let rtsp_port = server.local_port().expect("rtsp port");

    let (tx, rx) = watch::channel(false);
    let server_task = tokio::spawn(async move { server.run(rx).await });

    let mut client = TcpStream::connect(SocketAddr::from(([127, 0, 0, 1], rtsp_port)))
        .await
        .expect("connect");

    let mut setup1 = Dictionary::new();
    setup1.insert(
        String::from("deviceID"),
        Value::String(String::from("AA:BB:CC:DD:EE:FF")),
    );
    let (code, _) = send_rtsp(
        &mut client,
        "SETUP",
        "rtsp://127.0.0.1/1",
        1,
        &encode_plist(setup1),
    )
    .await;
    assert_eq!(code, 200);

    // Send malformed RTSP request to force an error exit inside the connection loop.
    client
        .write_all(b"GARBAGE_NO_SPACES\r\n\r\n")
        .await
        .expect("write garbage");

    for _ in 0..30 {
        if sink
            .events
            .lock()
            .expect("lock")
            .iter()
            .any(|e| matches!(e, SessionEvent::Disconnected))
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    assert!(
        sink.events
            .lock()
            .expect("lock")
            .iter()
            .any(|e| matches!(e, SessionEvent::Disconnected)),
        "error exit in RTSP loop must still clean up and emit Disconnected"
    );

    let _ = tx.send(true);
    server_task.await.expect("join").expect("clean server exit");
}

#[tokio::test]
async fn rtsp_set_and_get_parameter_volume_syncs_control_and_emits_events() {
    let cfg = test_config();
    let identity = IdentityKeyPair::generate();
    let sink = Arc::new(RecordingSink::default());
    let volume = Arc::new(VolumeControl::default());

    let server = RtspServer::bind(cfg, identity, Arc::clone(&sink) as Arc<dyn MediaSink>, None)
        .await
        .expect("bind rtsp")
        .with_volume_control(Arc::clone(&volume));
    let rtsp_port = server.local_port().expect("rtsp port");

    let (tx, rx) = watch::channel(false);
    let server_task = tokio::spawn(async move { server.run(rx).await });

    let mut client = TcpStream::connect(SocketAddr::from(([127, 0, 0, 1], rtsp_port)))
        .await
        .expect("connect");

    let (code, body) = send_rtsp(
        &mut client,
        "SET_PARAMETER",
        "rtsp://127.0.0.1/1",
        1,
        b"volume: -15.000000\r\n",
    )
    .await;
    assert_eq!(code, 200);
    assert!(body.is_empty());
    assert!((volume.volume() - 0.5).abs() < 1e-6);
    assert!(!volume.is_muted());

    let (code, get_body) = send_rtsp(
        &mut client,
        "GET_PARAMETER",
        "rtsp://127.0.0.1/1",
        2,
        b"volume\r\n",
    )
    .await;
    assert_eq!(code, 200);
    assert_eq!(get_body, b"volume: -15.000000\r\n");

    let (code, _) = send_rtsp(
        &mut client,
        "SET_PARAMETER",
        "rtsp://127.0.0.1/1",
        3,
        b"volume: -144.000000\r\n",
    )
    .await;
    assert_eq!(code, 200);
    assert!(volume.is_muted());
    assert!((volume.volume() - 0.5).abs() < 1e-6);

    let (code, muted_body) = send_rtsp(
        &mut client,
        "GET_PARAMETER",
        "rtsp://127.0.0.1/1",
        4,
        b"volume\r\n",
    )
    .await;
    assert_eq!(code, 200);
    assert_eq!(muted_body, b"volume: -144.000000\r\n");

    {
        let events = sink.events.lock().expect("lock");
        assert_eq!(
            events.as_slice(),
            &[
                SessionEvent::VolumeChanged { volume_db: -15.0 },
                SessionEvent::VolumeChanged { volume_db: -144.0 },
            ]
        );
    }

    drop(client);
    let _ = tx.send(true);
    server_task.await.expect("join").expect("clean server exit");
}
