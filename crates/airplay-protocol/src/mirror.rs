//! TCP screen mirroring video stream receiver.

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

use airplay_core::{MediaSink, SessionEvent, VideoCodec, VideoPacket};
use tokio::io::AsyncReadExt;
use tokio::net::{TcpListener, TcpSocket, TcpStream};
use tokio::sync::watch;
use tracing::{debug, info, trace, warn};

use crate::ProtocolError;
use crate::avcc::{
    MIRROR_HEADER_LEN, MirrorPacketHeader, MirrorPayloadType, avcc_frame_to_annex_b,
    parse_avcc_config,
};
use crate::crypto::MirrorCipher;
use crate::quality::LinkMetrics;

/// Hard cap on a single mirror payload (32 MiB) to guard against malformed headers.
const MAX_MIRROR_PAYLOAD_BYTES: usize = 32 * 1024 * 1024;
/// Upper bound on retained scratch buffer capacity between mirror video frames.
const MAX_RETAINED_SCRATCH_BYTES: usize = 2 * 1024 * 1024;

/// Accepts the AirPlay screen mirroring TCP connection and emits Annex-B video packets.
pub struct MirrorStreamServer {
    listener: TcpListener,
}

impl MirrorStreamServer {
    /// Binds a TCP listener for the mirroring video stream on `0.0.0.0:<port>`.
    pub async fn bind(port: u16) -> Result<Self, ProtocolError> {
        let addr = SocketAddr::from(([0, 0, 0, 0], port));
        let socket = TcpSocket::new_v4()?;
        let _ = socket.set_reuseaddr(true);
        let _ = socket.set_recv_buffer_size(4 * 1024 * 1024);
        let _ = socket.set_keepalive(true);
        socket.bind(addr)?;
        let listener = socket.listen(4)?;
        debug!(local_addr = %listener.local_addr()?, "mirror TCP server bound");
        Ok(Self { listener })
    }

    /// Returns the actual bound TCP port.
    pub fn local_port(&self) -> Result<u16, ProtocolError> {
        Ok(self.listener.local_addr()?.port())
    }

    /// Accepts one mirroring stream connection and processes packets until EOF or shutdown.
    pub async fn run(
        self,
        sink: Arc<dyn MediaSink>,
        cipher: Option<MirrorCipher>,
        shutdown_rx: watch::Receiver<bool>,
    ) -> Result<(), ProtocolError> {
        self.run_with_metrics(sink, cipher, None, None, shutdown_rx)
            .await
    }

    pub(crate) async fn run_with_metrics(
        self,
        sink: Arc<dyn MediaSink>,
        cipher: Option<MirrorCipher>,
        expected_peer: Option<IpAddr>,
        metrics: Option<Arc<LinkMetrics>>,
        mut shutdown_rx: watch::Receiver<bool>,
    ) -> Result<(), ProtocolError> {
        let stream = loop {
            tokio::select! {
                _ = crate::wait_for_shutdown(&mut shutdown_rx) => {
                    return Ok(());
                }
                accepted = self.listener.accept() => {
                    let (stream, peer) = accepted?;
                    if let Some(expected_ip) = expected_peer
                        && peer.ip() != expected_ip
                    {
                        warn!(%peer, %expected_ip, "rejected mirror TCP connection from unexpected peer");
                        continue;
                    }
                    info!(%peer, "mirror video stream connected");
                    break stream;
                }
            }
        };

        stream.set_nodelay(true)?;
        process_mirror_stream(stream, sink, cipher, metrics, shutdown_rx).await
    }
}

enum ReadOutcome {
    Complete,
    Eof,
    Shutdown,
}

async fn process_mirror_stream(
    mut stream: TcpStream,
    sink: Arc<dyn MediaSink>,
    mut cipher: Option<MirrorCipher>,
    metrics: Option<Arc<LinkMetrics>>,
    mut shutdown_rx: watch::Receiver<bool>,
) -> Result<(), ProtocolError> {
    let mut header_buf = [0u8; MIRROR_HEADER_LEN];
    let mut payload = Vec::with_capacity(64 * 1024);
    let mut nal_length_size = 4usize;

    loop {
        match read_exact_or_shutdown(&mut stream, &mut header_buf, &mut shutdown_rx).await? {
            ReadOutcome::Complete => {}
            ReadOutcome::Eof | ReadOutcome::Shutdown => break,
        }

        let header = MirrorPacketHeader::parse(&header_buf)?;
        let payload_len = usize::try_from(header.payload_size).map_err(|_| {
            ProtocolError::InvalidPacket(String::from("payload_size exceeds usize"))
        })?;
        if payload_len > MAX_MIRROR_PAYLOAD_BYTES {
            return Err(ProtocolError::InvalidPacket(format!(
                "mirror payload too large: {payload_len} bytes"
            )));
        }
        if payload_len == 0 {
            if matches!(
                header.payload_type,
                MirrorPayloadType::Heartbeat | MirrorPayloadType::StreamingReport
            ) {
                if let Some(m) = &metrics {
                    m.record_video_heartbeat();
                }
                trace!(payload_type = ?header.payload_type, "received mirror keepalive packet");
            }
            continue;
        }

        if !read_payload_into(&mut stream, payload_len, &mut payload, &mut shutdown_rx).await? {
            break;
        }

        match header.payload_type {
            MirrorPayloadType::CodecConfig => {
                let cfg = match parse_avcc_config(&payload) {
                    Ok(cfg) => cfg,
                    Err(err) => {
                        warn!(error = %err, payload_len, "dropped malformed AVCC codec config");
                        if let Some(m) = &metrics {
                            m.record_video_error();
                        }
                        continue;
                    }
                };
                nal_length_size = cfg.nal_length_size;
                if let Some(m) = &metrics {
                    m.record_video_packet(payload_len);
                }
                if let (Some(width), Some(height)) = (header.width, header.height) {
                    sink.on_event(SessionEvent::StreamConfigured {
                        width,
                        height,
                        codec: VideoCodec::H264,
                    })?;
                }
                sink.on_video(VideoPacket {
                    pts_us: ntp_to_micros(header.ntp_timestamp),
                    is_config: true,
                    codec: VideoCodec::H264,
                    data: cfg.annex_b_headers,
                })?;
            }
            MirrorPayloadType::VideoFrame => {
                if let Some(active_cipher) = cipher.as_mut() {
                    active_cipher.decrypt_in_place(&mut payload);
                }
                let annex_b = match avcc_frame_to_annex_b(&payload, nal_length_size) {
                    Ok(annex_b) => annex_b,
                    Err(err) => {
                        warn!(error = %err, payload_len, "dropped malformed AVCC video frame");
                        if let Some(m) = &metrics {
                            m.record_video_error();
                        }
                        continue;
                    }
                };
                if let Some(m) = &metrics {
                    m.record_video_packet(payload_len);
                }
                sink.on_video(VideoPacket {
                    pts_us: ntp_to_micros(header.ntp_timestamp),
                    is_config: false,
                    codec: VideoCodec::H264,
                    data: annex_b,
                })?;
            }
            MirrorPayloadType::Heartbeat | MirrorPayloadType::StreamingReport => {
                if let Some(m) = &metrics {
                    m.record_video_heartbeat();
                }
                trace!(payload_type = ?header.payload_type, payload_len, "received mirror keepalive packet");
            }
            MirrorPayloadType::Unknown(code) => {
                warn!(code, payload_len, "unknown mirror payload type");
            }
        }

        if payload.capacity() > MAX_RETAINED_SCRATCH_BYTES {
            payload.clear();
            payload.shrink_to(MAX_RETAINED_SCRATCH_BYTES);
        }
    }

    Ok(())
}

async fn read_payload_into(
    stream: &mut TcpStream,
    payload_len: usize,
    payload: &mut Vec<u8>,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> Result<bool, ProtocolError> {
    payload.resize(payload_len, 0);
    let mut read = 0usize;

    while read < payload_len {
        tokio::select! {
            _ = crate::wait_for_shutdown(shutdown_rx) => {
                return Ok(false);
            }
            res = stream.read(&mut payload[read..payload_len]) => {
                let n = res?;
                if n == 0 {
                    return Err(ProtocolError::InvalidPacket(String::from(
                        "mirror stream closed mid-payload",
                    )));
                }
                read += n;
            }
        }
    }

    Ok(true)
}

async fn read_exact_or_shutdown(
    stream: &mut TcpStream,
    buf: &mut [u8],
    shutdown_rx: &mut watch::Receiver<bool>,
) -> Result<ReadOutcome, ProtocolError> {
    let mut read = 0usize;
    while read < buf.len() {
        tokio::select! {
            _ = crate::wait_for_shutdown(shutdown_rx) => {
                return Ok(ReadOutcome::Shutdown);
            }
            res = stream.read(&mut buf[read..]) => {
                let n = res?;
                if n == 0 {
                    if read == 0 {
                        return Ok(ReadOutcome::Eof);
                    }
                    return Err(ProtocolError::InvalidPacket(String::from(
                        "unexpected EOF reading mirror packet",
                    )));
                }
                read += n;
            }
        }
    }
    Ok(ReadOutcome::Complete)
}

fn ntp_to_micros(ntp_ts: u64) -> u64 {
    let secs = ntp_ts >> 32;
    let frac = ntp_ts & 0xFFFF_FFFF;
    let sub_us = (frac * 1_000_000) >> 32;
    secs.saturating_mul(1_000_000).saturating_add(sub_us)
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use airplay_core::{AudioPacket, CoreError};
    use tokio::io::AsyncWriteExt;

    use super::*;

    #[derive(Default)]
    struct RecordingSink {
        videos: Mutex<Vec<VideoPacket>>,
        events: Mutex<Vec<SessionEvent>>,
    }

    impl MediaSink for RecordingSink {
        fn on_video(&self, packet: VideoPacket) -> Result<(), CoreError> {
            self.videos.lock().expect("lock").push(packet);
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

    fn build_header(payload_len: usize, payload_type: u16, w: f32, h: f32) -> [u8; 128] {
        let mut hdr = [0u8; 128];
        hdr[0..4].copy_from_slice(&(payload_len as u32).to_le_bytes());
        hdr[4..6].copy_from_slice(&payload_type.to_le_bytes());
        hdr[8..16].copy_from_slice(&(1u64 << 32).to_le_bytes());
        hdr[16..20].copy_from_slice(&w.to_le_bytes());
        hdr[20..24].copy_from_slice(&h.to_le_bytes());
        hdr
    }

    #[tokio::test]
    async fn loopback_mirror_stream_decrypts_and_converts_to_annex_b() {
        let server = MirrorStreamServer::bind(0).await.expect("bind loopback");
        let port = server.local_port().expect("port");
        let sink = Arc::new(RecordingSink::default());
        let (tx, rx) = watch::channel(false);

        let ekey = [0x11u8; 16];
        let conn_id = 42u64;
        let server_cipher = MirrorCipher::new(&ekey, conn_id).expect("server cipher");
        let mut client_cipher = MirrorCipher::new(&ekey, conn_id).expect("client cipher");

        let sink_clone: Arc<dyn MediaSink> = Arc::clone(&sink) as Arc<dyn MediaSink>;
        let server_task =
            tokio::spawn(async move { server.run(sink_clone, Some(server_cipher), rx).await });

        let mut client = TcpStream::connect(SocketAddr::from(([127, 0, 0, 1], port)))
            .await
            .expect("connect");

        let sps = [0x67, 0x64, 0x00, 0x28];
        let pps = [0x68, 0xEE, 0x3C, 0x80];
        let mut avcc = vec![0x01, 0x64, 0x00, 0x28, 0xFF, 0xE1];
        avcc.extend_from_slice(&(sps.len() as u16).to_be_bytes());
        avcc.extend_from_slice(&sps);
        avcc.push(1);
        avcc.extend_from_slice(&(pps.len() as u16).to_be_bytes());
        avcc.extend_from_slice(&pps);

        let cfg_hdr = build_header(avcc.len(), 1, 1170.0, 2532.0);
        client.write_all(&cfg_hdr).await.expect("write cfg hdr");
        client.write_all(&avcc).await.expect("write cfg body");

        let idr = [0x65, 0x88, 0x84, 0x21];
        let mut frame = Vec::new();
        frame.extend_from_slice(&(idr.len() as u32).to_be_bytes());
        frame.extend_from_slice(&idr);
        client_cipher.decrypt_in_place(&mut frame);

        let frame_hdr = build_header(frame.len(), 0, 0.0, 0.0);
        client.write_all(&frame_hdr).await.expect("write frame hdr");
        client.write_all(&frame).await.expect("write frame body");
        client.shutdown().await.expect("shutdown client");

        server_task.await.expect("join").expect("server clean exit");
        drop(tx);

        let events = sink.events.lock().expect("events");
        assert_eq!(
            events.as_slice(),
            &[SessionEvent::StreamConfigured {
                width: 1170,
                height: 2532,
                codec: VideoCodec::H264,
            }]
        );

        let videos = sink.videos.lock().expect("videos");
        assert_eq!(videos.len(), 2);
        assert!(videos[0].is_config);
        assert_eq!(
            videos[0].data,
            vec![
                0, 0, 0, 1, 0x67, 0x64, 0x00, 0x28, // SPS
                0, 0, 0, 1, 0x68, 0xEE, 0x3C, 0x80, // PPS
            ]
        );
        assert!(!videos[1].is_config);
        assert_eq!(videos[1].data, vec![0, 0, 0, 1, 0x65, 0x88, 0x84, 0x21]);
    }

    #[tokio::test]
    async fn clean_shutdown_mid_payload_returns_ok() {
        let server = MirrorStreamServer::bind(0).await.expect("bind loopback");
        let port = server.local_port().expect("port");
        let sink = Arc::new(RecordingSink::default());
        let (tx, rx) = watch::channel(false);

        let sink_clone: Arc<dyn MediaSink> = Arc::clone(&sink) as Arc<dyn MediaSink>;
        let server_task = tokio::spawn(async move { server.run(sink_clone, None, rx).await });

        let mut client = TcpStream::connect(SocketAddr::from(([127, 0, 0, 1], port)))
            .await
            .expect("connect");
        let hdr = build_header(1024, 0, 0.0, 0.0);
        client.write_all(&hdr).await.expect("write header");
        client
            .write_all(&[0xAA; 16])
            .await
            .expect("write partial body");
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;

        let _ = tx.send(true);
        server_task.await.expect("join").expect("clean shutdown ok");
    }

    #[tokio::test]
    async fn corrupted_avcc_frame_does_not_abort_mirror_stream() {
        use std::sync::atomic::Ordering;

        let server = MirrorStreamServer::bind(0).await.expect("bind loopback");
        let port = server.local_port().expect("port");
        let sink = Arc::new(RecordingSink::default());
        let metrics = Arc::new(LinkMetrics::new());
        let (tx, rx) = watch::channel(false);

        let sink_clone: Arc<dyn MediaSink> = Arc::clone(&sink) as Arc<dyn MediaSink>;
        let server_metrics = Arc::clone(&metrics);
        let server_task = tokio::spawn(async move {
            server
                .run_with_metrics(sink_clone, None, None, Some(server_metrics), rx)
                .await
        });

        let mut client = TcpStream::connect(SocketAddr::from(([127, 0, 0, 1], port)))
            .await
            .expect("connect");

        // Send 1 corrupted AVCC video frame (claims 4096-byte NAL in a 6-byte payload).
        let mut bad_frame = Vec::new();
        bad_frame.extend_from_slice(&4096u32.to_be_bytes());
        bad_frame.extend_from_slice(&[0x65, 0x88]);
        let bad_hdr = build_header(bad_frame.len(), 0, 0.0, 0.0);
        client.write_all(&bad_hdr).await.expect("write bad hdr");
        client.write_all(&bad_frame).await.expect("write bad body");

        // Send 1 valid IDR video frame immediately after.
        let idr = [0x65, 0x88, 0x84, 0x21];
        let mut good_frame = Vec::new();
        good_frame.extend_from_slice(&(idr.len() as u32).to_be_bytes());
        good_frame.extend_from_slice(&idr);
        let good_hdr = build_header(good_frame.len(), 0, 0.0, 0.0);
        client.write_all(&good_hdr).await.expect("write good hdr");
        client
            .write_all(&good_frame)
            .await
            .expect("write good body");
        client.shutdown().await.expect("shutdown client");

        server_task.await.expect("join").expect("server clean exit");
        drop(tx);

        let videos = sink.videos.lock().expect("videos");
        assert_eq!(videos.len(), 1);
        assert!(!videos[0].is_config);
        assert_eq!(videos[0].data, vec![0, 0, 0, 1, 0x65, 0x88, 0x84, 0x21]);
        assert_eq!(metrics.video_packet_errors.load(Ordering::Relaxed), 1);
        assert_eq!(metrics.video_frames.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn heartbeat_and_streaming_report_refresh_video_liveness_timestamp() {
        use std::sync::atomic::Ordering;

        let server = MirrorStreamServer::bind(0).await.expect("bind loopback");
        let port = server.local_port().expect("port");
        let sink = Arc::new(RecordingSink::default());
        let metrics = Arc::new(LinkMetrics::new());
        let (tx, rx) = watch::channel(false);

        let sink_clone: Arc<dyn MediaSink> = Arc::clone(&sink) as Arc<dyn MediaSink>;
        let server_metrics = Arc::clone(&metrics);
        let server_task = tokio::spawn(async move {
            server
                .run_with_metrics(sink_clone, None, None, Some(server_metrics), rx)
                .await
        });

        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        let mut client = TcpStream::connect(SocketAddr::from(([127, 0, 0, 1], port)))
            .await
            .expect("connect");

        // Send a 0-byte Heartbeat (type 2) and a 4-byte StreamingReport (type 5).
        let hb_hdr = build_header(0, 2, 0.0, 0.0);
        client.write_all(&hb_hdr).await.expect("write heartbeat");
        let report_hdr = build_header(4, 5, 0.0, 0.0);
        client
            .write_all(&report_hdr)
            .await
            .expect("write report hdr");
        client
            .write_all(&[1, 2, 3, 4])
            .await
            .expect("write report body");
        client.shutdown().await.expect("shutdown client");

        server_task.await.expect("join").expect("server clean exit");
        drop(tx);

        assert!(
            metrics.last_video_rx_ms.load(Ordering::Relaxed) >= 20,
            "heartbeat/streaming report must update last_video_rx_ms"
        );
        assert_eq!(metrics.video_frames.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn mirror_server_rejects_unexpected_peer_ip() {
        use std::net::Ipv4Addr;

        let server = MirrorStreamServer::bind(0).await.expect("bind loopback");
        let port = server.local_port().expect("port");
        let sink = Arc::new(RecordingSink::default());
        let (tx, rx) = watch::channel(false);

        let sink_clone: Arc<dyn MediaSink> = Arc::clone(&sink) as Arc<dyn MediaSink>;
        let server_task = tokio::spawn(async move {
            server
                .run_with_metrics(
                    sink_clone,
                    None,
                    Some(IpAddr::V4(Ipv4Addr::new(10, 255, 255, 1))),
                    None,
                    rx,
                )
                .await
        });

        let mut client = TcpStream::connect(SocketAddr::from(([127, 0, 0, 1], port)))
            .await
            .expect("connect");
        let mut buf = [0u8; 16];
        let read_res =
            tokio::time::timeout(std::time::Duration::from_secs(2), client.read(&mut buf))
                .await
                .expect("rejected peer should close promptly");
        // Rejected peer receives EOF or ConnectionReset without ever entering frame processing.
        assert!(matches!(read_res, Ok(0) | Err(_)));

        let _ = tx.send(true);
        server_task.await.expect("join").expect("clean shutdown");
        assert!(sink.videos.lock().expect("videos").is_empty());
    }
}
