//! RAOP real-time UDP audio receiver (stream type 96).

use std::collections::BTreeMap;
use std::collections::btree_map::Entry;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

use airplay_core::{AudioCodec, AudioPacket, AudioStreamParams, MediaSink, QualityMode};
use tokio::net::UdpSocket;
use tokio::sync::watch;
use tracing::{debug, trace, warn};

use crate::ProtocolError;
use crate::crypto::AudioCipher;
use crate::quality::LinkMetrics;

const RTP_HEADER_LEN: usize = 12;
const RTP_PAYLOAD_TYPE_RAOP: u8 = 0x60;
const REORDER_WINDOW: usize = 8;

/// Receives RAOP RTP audio packets over UDP, decrypts AES-128-CBC payloads, and forwards [`AudioPacket`]s.
pub struct AudioStreamServer {
    data_socket: UdpSocket,
    control_socket: UdpSocket,
}

impl AudioStreamServer {
    /// Binds the audio data UDP socket on `0.0.0.0:<data_port>` and an ephemeral control UDP socket.
    pub async fn bind(data_port: u16) -> Result<Self, ProtocolError> {
        let data_addr = SocketAddr::from(([0, 0, 0, 0], data_port));
        let ctrl_addr = SocketAddr::from(([0, 0, 0, 0], 0));
        let data_socket = UdpSocket::bind(data_addr).await?;
        let control_socket = UdpSocket::bind(ctrl_addr).await?;
        debug!(
            data_port = data_socket.local_addr()?.port(),
            control_port = control_socket.local_addr()?.port(),
            "audio UDP sockets bound"
        );
        Ok(Self {
            data_socket,
            control_socket,
        })
    }

    /// Returns the bound UDP port for incoming audio data packets.
    pub fn data_port(&self) -> Result<u16, ProtocolError> {
        Ok(self.data_socket.local_addr()?.port())
    }

    /// Returns the bound UDP port for RTCP / retransmit control packets.
    pub fn control_port(&self) -> Result<u16, ProtocolError> {
        Ok(self.control_socket.local_addr()?.port())
    }

    /// Processes incoming RTP audio packets until `shutdown_rx` signals `true`.
    pub async fn run(
        self,
        sink: Arc<dyn MediaSink>,
        codec: AudioCodec,
        params: AudioStreamParams,
        cipher: Option<AudioCipher>,
        expected_peer: Option<IpAddr>,
        shutdown_rx: watch::Receiver<bool>,
    ) -> Result<(), ProtocolError> {
        self.run_with_metrics(
            sink,
            codec,
            params,
            cipher,
            expected_peer,
            None,
            None,
            shutdown_rx,
        )
        .await
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "preserves explicit stream parameters alongside telemetry and RTCP peer port"
    )]
    pub(crate) async fn run_with_metrics(
        self,
        sink: Arc<dyn MediaSink>,
        codec: AudioCodec,
        params: AudioStreamParams,
        cipher: Option<AudioCipher>,
        expected_peer: Option<IpAddr>,
        remote_control_port: Option<u16>,
        metrics: Option<Arc<LinkMetrics>>,
        mut shutdown_rx: watch::Receiver<bool>,
    ) -> Result<(), ProtocolError> {
        let mut data_buf = [0u8; 4096];
        let mut ctrl_buf = [0u8; 2048];
        let mut reorder = RtpReorderBuffer::default();
        let mut remote_control_addr = match (expected_peer, remote_control_port) {
            (Some(ip), Some(port)) if port > 0 => Some(SocketAddr::new(ip, port)),
            _ => None,
        };

        loop {
            tokio::select! {
                _ = crate::wait_for_shutdown(&mut shutdown_rx) => {
                    break;
                }
                recv = self.data_socket.recv_from(&mut data_buf) => {
                    let (len, peer) = match recv {
                        Ok(res) => res,
                        Err(err) if crate::is_transient_udp_error(&err) => {
                            debug!(error = %err, "ignoring transient audio data UDP error");
                            continue;
                        }
                        Err(err) => return Err(err.into()),
                    };
                    if let Some(expected_ip) = expected_peer
                        && peer.ip() != expected_ip
                    {
                        continue;
                    }
                    let max_window = reorder_window_for_metrics(metrics.as_deref());
                    match handle_audio_packet(
                        &data_buf[..len],
                        sink.as_ref(),
                        codec,
                        params,
                        cipher.as_ref(),
                        &mut reorder,
                        max_window,
                        metrics.as_deref(),
                    ) {
                        Ok((_accepted, nack)) => {
                            send_nack(&self.control_socket, remote_control_addr, nack).await;
                        }
                        Err(err) => {
                            warn!(%peer, error = %err, "dropped malformed audio RTP packet");
                        }
                    }
                }
                ctrl = self.control_socket.recv_from(&mut ctrl_buf) => {
                    let (len, peer) = match ctrl {
                        Ok(res) => res,
                        Err(err) if crate::is_transient_udp_error(&err) => {
                            debug!(error = %err, "ignoring transient audio control UDP error");
                            continue;
                        }
                        Err(err) => return Err(err.into()),
                    };
                    if let Some(expected_ip) = expected_peer
                        && peer.ip() != expected_ip
                    {
                        continue;
                    }
                    if len < 4 || (ctrl_buf[0] >> 6) != 2 {
                        trace!(%peer, len, "ignored malformed audio control packet");
                        continue;
                    }
                    remote_control_addr = Some(peer);
                    trace!(%peer, len, "received audio control packet");
                    if len > 4 && ctrl_buf[1] == 0xD6 {
                        let max_window = reorder_window_for_metrics(metrics.as_deref());
                        match handle_audio_packet(
                            &ctrl_buf[4..len],
                            sink.as_ref(),
                            codec,
                            params,
                            cipher.as_ref(),
                            &mut reorder,
                            max_window,
                            metrics.as_deref(),
                        ) {
                            Ok((accepted, nack)) => {
                                if let Some(m) = &metrics
                                    && accepted
                                {
                                    m.record_audio_recovered();
                                }
                                send_nack(&self.control_socket, remote_control_addr, nack).await;
                            }
                            Err(err) => {
                                warn!(%peer, error = %err, "dropped malformed retransmitted audio RTP packet");
                            }
                        }
                    }
                }
            }
        }

        Ok(())
    }
}

fn parse_rtp_packet(packet: &[u8]) -> Option<(u16, u32, &[u8])> {
    if packet.len() <= RTP_HEADER_LEN {
        return None;
    }
    if (packet[0] >> 6) != 2 {
        return None;
    }
    if (packet[1] & 0x7F) != RTP_PAYLOAD_TYPE_RAOP {
        return None;
    }

    let csrc_bytes = usize::from(packet[0] & 0x0F) * 4;
    let mut offset = RTP_HEADER_LEN + csrc_bytes;
    if offset > packet.len() {
        return None;
    }

    if (packet[0] & 0x10) != 0 {
        if offset + 4 > packet.len() {
            return None;
        }
        let ext_words = usize::from(u16::from_be_bytes([packet[offset + 2], packet[offset + 3]]));
        offset = offset.checked_add(4 + ext_words * 4)?;
        if offset > packet.len() {
            return None;
        }
    }

    let mut end = packet.len();
    if (packet[0] & 0x20) != 0 {
        if end <= offset {
            return None;
        }
        let pad_len = usize::from(packet[end - 1]);
        if pad_len == 0 || end.saturating_sub(offset) < pad_len {
            return None;
        }
        end -= pad_len;
    }

    if offset >= end {
        return None;
    }

    let seq = u16::from_be_bytes([packet[2], packet[3]]);
    let rtp_ts = u32::from_be_bytes([packet[4], packet[5], packet[6], packet[7]]);
    Some((seq, rtp_ts, &packet[offset..end]))
}

fn reorder_window_for_metrics(metrics: Option<&LinkMetrics>) -> usize {
    match metrics.map(LinkMetrics::quality_mode) {
        Some(QualityMode::Balanced) => 12,
        Some(QualityMode::Resilient) => 16,
        Some(QualityMode::High) | None => REORDER_WINDOW,
    }
}

async fn send_nack(
    control_socket: &UdpSocket,
    remote_control_addr: Option<SocketAddr>,
    nack: Option<(u16, u16)>,
) {
    let (Some((first_missed, count)), Some(ctrl_addr)) = (nack, remote_control_addr) else {
        return;
    };
    let [first_hi, first_lo] = first_missed.to_be_bytes();
    let [count_hi, count_lo] = count.to_be_bytes();
    let nack_pkt = [
        0x80, 0xD5, 0x00, 0x01, first_hi, first_lo, count_hi, count_lo,
    ];
    let _ = control_socket.send_to(&nack_pkt, ctrl_addr).await;
}

#[derive(Default)]
struct RtpReorderBuffer {
    next_ext_seq: Option<u64>,
    last_nack_seq: Option<u16>,
    buffered: BTreeMap<u64, AudioPacket>,
}

impl RtpReorderBuffer {
    fn will_accept(&self, seq: u16) -> bool {
        let Some(expected_ext) = self.next_ext_seq else {
            return true;
        };
        let expected = (expected_ext & 0xFFFF) as u16;
        let diff = seq.wrapping_sub(expected) as i16;
        if diff == 0 {
            true
        } else if diff < 0 {
            diff <= -1000
        } else {
            let ext_seq = expected_ext + (diff as u64);
            !self.buffered.contains_key(&ext_seq)
        }
    }

    fn push(
        &mut self,
        seq: u16,
        packet: AudioPacket,
        max_window: usize,
    ) -> (Vec<AudioPacket>, Option<(u16, u16)>, u64) {
        let max_window = max_window.max(1);
        let mut ready = Vec::new();
        let Some(expected_ext) = self.next_ext_seq else {
            self.next_ext_seq = Some(u64::from(seq) + 1);
            ready.push(packet);
            return (ready, None, 0);
        };

        let expected = (expected_ext & 0xFFFF) as u16;
        let diff = seq.wrapping_sub(expected) as i16;
        if diff == 0 {
            self.last_nack_seq = None;
            ready.push(packet);
            let mut next_ext = expected_ext + 1;
            while let Some(pkt) = self.buffered.remove(&next_ext) {
                ready.push(pkt);
                next_ext += 1;
            }
            self.next_ext_seq = Some(next_ext);
            return (ready, None, 0);
        }

        if diff < 0 {
            // Stale duplicate packet inside wrap window -> drop; large jump -> resync.
            if diff > -1000 {
                return (ready, None, 0);
            }
            self.buffered.clear();
            self.last_nack_seq = None;
            self.next_ext_seq = Some(u64::from(seq) + 1);
            ready.push(packet);
            return (ready, None, 0);
        }

        // Future packet: emit one NACK for the gap at `expected` if not already requested.
        let mut nack = None;
        if self.last_nack_seq != Some(expected) {
            self.last_nack_seq = Some(expected);
            nack = Some((expected, u16::try_from(diff).unwrap_or(8).clamp(1, 8)));
        }

        let ext_seq = expected_ext + (diff as u64);
        match self.buffered.entry(ext_seq) {
            Entry::Occupied(_) => return (ready, nack, 0),
            Entry::Vacant(slot) => {
                slot.insert(packet);
            }
        }

        let mut skipped_lost_count = 0u64;
        if usize::try_from(diff).unwrap_or(usize::MAX) >= max_window
            || self.buffered.len() >= max_window
        {
            let mut cur_expected = expected_ext;
            while let Some((buffered_ext, pkt)) = self.buffered.pop_first() {
                skipped_lost_count =
                    skipped_lost_count.saturating_add(buffered_ext.saturating_sub(cur_expected));
                ready.push(pkt);
                let mut next_ext = buffered_ext + 1;
                while let Some(contiguous_pkt) = self.buffered.remove(&next_ext) {
                    ready.push(contiguous_pkt);
                    next_ext += 1;
                }
                cur_expected = next_ext;
                self.next_ext_seq = Some(next_ext);
                self.last_nack_seq = None;

                let head_too_far = self.buffered.first_key_value().is_some_and(|(&k, _)| {
                    usize::try_from(k.saturating_sub(next_ext)).unwrap_or(usize::MAX) >= max_window
                });
                if self.buffered.len() < max_window && !head_too_far {
                    break;
                }
            }
        }

        if skipped_lost_count > 0 {
            nack = None;
        }

        (ready, nack, skipped_lost_count)
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal RTP packet processing helper"
)]
fn handle_audio_packet(
    packet: &[u8],
    sink: &dyn MediaSink,
    codec: AudioCodec,
    params: AudioStreamParams,
    cipher: Option<&AudioCipher>,
    reorder: &mut RtpReorderBuffer,
    max_window: usize,
    metrics: Option<&LinkMetrics>,
) -> Result<(bool, Option<(u16, u16)>), ProtocolError> {
    let Some((seq, rtp_ts, raw_payload)) = parse_rtp_packet(packet) else {
        return Ok((false, None));
    };

    if !reorder.will_accept(seq) {
        return Ok((false, None));
    }

    let sample_rate = u64::from(params.sample_rate.max(1));
    let pts_us = (u64::from(rtp_ts) * 1_000_000) / sample_rate;

    let mut payload = raw_payload.to_vec();
    if let Some(active_cipher) = cipher {
        active_cipher.decrypt_in_place(&mut payload)?;
    }

    let pkt = AudioPacket {
        pts_us,
        codec,
        params,
        data: payload,
    };
    let (ready, nack, skipped) = reorder.push(seq, pkt, max_window);
    if let Some(m) = metrics {
        m.record_audio_received();
    }
    if skipped > 0
        && let Some(m) = metrics
    {
        m.record_audio_lost(skipped);
    }
    for ordered_pkt in ready {
        sink.on_audio(ordered_pkt)?;
    }
    Ok((true, nack))
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use aes::Aes128;
    use airplay_core::{CoreError, SessionEvent, VideoPacket};
    use cbc::cipher::block_padding::NoPadding;
    use cbc::cipher::{BlockEncryptMut, KeyIvInit};

    use super::*;

    #[derive(Default)]
    struct AudioCaptureSink {
        packets: Mutex<Vec<AudioPacket>>,
    }

    impl MediaSink for AudioCaptureSink {
        fn on_video(&self, _packet: VideoPacket) -> Result<(), CoreError> {
            Ok(())
        }

        fn on_audio(&self, packet: AudioPacket) -> Result<(), CoreError> {
            self.packets.lock().expect("lock").push(packet);
            Ok(())
        }

        fn on_event(&self, _event: SessionEvent) -> Result<(), CoreError> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn loopback_udp_audio_decrypts_rtp_payload() {
        let server = AudioStreamServer::bind(0).await.expect("bind audio");
        let port = server.data_port().expect("data port");
        let sink = Arc::new(AudioCaptureSink::default());
        let (tx, rx) = watch::channel(false);

        let key = [0x77u8; 16];
        let iv = [0x88u8; 16];
        let cipher = AudioCipher::from_fairplay_and_ecdh(&key, None, iv);

        let sink_dyn: Arc<dyn MediaSink> = Arc::clone(&sink) as Arc<dyn MediaSink>;
        let task = tokio::spawn(async move {
            server
                .run(
                    sink_dyn,
                    AudioCodec::AacEld,
                    AudioStreamParams::default(),
                    Some(cipher),
                    None,
                    rx,
                )
                .await
        });

        let plaintext = b"aac-eld-frame-16aac-eld-frame-32tail";
        let mut payload = plaintext.to_vec();
        let enc = cbc::Encryptor::<Aes128>::new_from_slices(&key, &iv).expect("enc");
        enc.encrypt_padded_mut::<NoPadding>(&mut payload[..32], 32)
            .expect("encrypt");

        let mut rtp = vec![0x80, 0x60, 0x00, 0x01];
        rtp.extend_from_slice(&44_100u32.to_be_bytes());
        rtp.extend_from_slice(&[0u8; 4]);
        rtp.extend_from_slice(&payload);

        let client = UdpSocket::bind("127.0.0.1:0").await.expect("bind client");
        client
            .send_to(&rtp, SocketAddr::from(([127, 0, 0, 1], port)))
            .await
            .expect("send rtp");

        for _ in 0..20 {
            if !sink.packets.lock().expect("lock").is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }

        let _ = tx.send(true);
        task.await.expect("join").expect("clean exit");

        let captured = sink.packets.lock().expect("lock");
        assert_eq!(captured.len(), 1);
        assert_eq!(captured[0].codec, AudioCodec::AacEld);
        assert_eq!(captured[0].pts_us, 1_000_000);
        assert_eq!(&captured[0].data, plaintext);
    }

    #[test]
    fn parse_rtp_packet_strips_csrc_extension_and_padding() {
        // V=2, P=1, X=1, CC=1 -> 0x80 | 0x20 | 0x10 | 0x01 = 0xB1
        let mut pkt = vec![0xB1, 0x60, 0x00, 0x2A];
        pkt.extend_from_slice(&48_000u32.to_be_bytes());
        pkt.extend_from_slice(&[0u8; 4]); // SSRC
        pkt.extend_from_slice(&[0x11; 4]); // 1 CSRC
        pkt.extend_from_slice(&[0xBE, 0xDE, 0x00, 0x01]); // extension header (1 word)
        pkt.extend_from_slice(&[0x22; 4]); // extension data
        pkt.extend_from_slice(b"AUDIO");
        pkt.extend_from_slice(&[0x00, 0x00, 0x03]); // 3 bytes padding

        let (seq, ts, payload) = parse_rtp_packet(&pkt).expect("valid rtp");
        assert_eq!(seq, 42);
        assert_eq!(ts, 48_000);
        assert_eq!(payload, b"AUDIO");
    }

    #[test]
    fn reorder_buffer_fixes_out_of_order_and_drops_duplicates() {
        let mut buf = RtpReorderBuffer::default();
        let make = |n: u8| AudioPacket {
            pts_us: u64::from(n),
            codec: AudioCodec::Pcm,
            params: AudioStreamParams::default(),
            data: vec![n],
        };

        assert_eq!(buf.push(10, make(10), REORDER_WINDOW).0.len(), 1);
        // Duplicate of 10 -> dropped
        assert!(buf.push(10, make(10), REORDER_WINDOW).0.is_empty());
        // Packet 12 arrives before 11 -> buffered and emits NACK for 11
        let (out12, nack12, skipped12) = buf.push(12, make(12), REORDER_WINDOW);
        assert!(out12.is_empty());
        assert_eq!(nack12, Some((11, 1)));
        assert_eq!(skipped12, 0);
        // Packet 13 arrives while 11 is still missing -> NACK deduplicated
        let (out13, nack13, skipped13) = buf.push(13, make(13), REORDER_WINDOW);
        assert!(out13.is_empty());
        assert_eq!(nack13, None);
        assert_eq!(skipped13, 0);
        // Packet 11 arrives -> emits 11, 12, 13 in order
        let (out, nack11, skipped11) = buf.push(11, make(11), REORDER_WINDOW);
        assert_eq!(nack11, None);
        assert_eq!(skipped11, 0);
        assert_eq!(out.len(), 3);
        assert_eq!(out[0].data, vec![11]);
        assert_eq!(out[1].data, vec![12]);
        assert_eq!(out[2].data, vec![13]);
    }

    #[test]
    fn reorder_buffer_counts_skipped_losses_on_window_overflow() {
        let mut buf = RtpReorderBuffer::default();
        let make = |n: u16| AudioPacket {
            pts_us: u64::from(n),
            codec: AudioCodec::Pcm,
            params: AudioStreamParams::default(),
            data: n.to_be_bytes().to_vec(),
        };

        assert_eq!(buf.push(65534, make(65534), 8).0.len(), 1);
        // Seq 65535 and 0 missing, seq 1 arrives -> NACK (65535, 2)
        let (ready, nack, skipped) = buf.push(1, make(1), 8);
        assert!(ready.is_empty());
        assert_eq!(nack, Some((65535, 2)));
        assert_eq!(skipped, 0);

        // Seq 7 arrives (diff = 8 >= max_window 8) -> flushes 1 and counts 65535 & 0 as skipped (2).
        let (ready, overflow_nack, skipped) = buf.push(7, make(7), 8);
        assert_eq!(skipped, 2);
        assert_eq!(overflow_nack, None);
        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0].data, 1u16.to_be_bytes().to_vec());
    }

    #[test]
    fn reorder_buffer_clears_stale_nack_on_immediate_flush() {
        let mut buf = RtpReorderBuffer::default();
        let make = |n: u16| AudioPacket {
            pts_us: u64::from(n),
            codec: AudioCodec::Pcm,
            params: AudioStreamParams::default(),
            data: n.to_be_bytes().to_vec(),
        };

        assert_eq!(buf.push(10, make(10), 8).0.len(), 1);
        // Jump by 10 (>= window 8) flushes immediately and must NOT emit a stale NACK for 11..19.
        let (ready, nack, skipped) = buf.push(20, make(20), 8);
        assert_eq!(skipped, 9);
        assert_eq!(nack, None);
        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0].data, 20u16.to_be_bytes().to_vec());
    }

    #[tokio::test]
    async fn rtcp_nack_recovers_missing_audio_packet() {
        use std::net::Ipv4Addr;
        use std::sync::atomic::Ordering;
        use std::time::Duration;

        let server = AudioStreamServer::bind(0).await.expect("bind audio");
        let data_port = server.data_port().expect("data port");
        let ctrl_port = server.control_port().expect("control port");
        let sink = Arc::new(AudioCaptureSink::default());
        let metrics = Arc::new(LinkMetrics::new());
        let (tx, rx) = watch::channel(false);

        let client_data = UdpSocket::bind("127.0.0.1:0")
            .await
            .expect("bind client data");
        let client_ctrl = UdpSocket::bind("127.0.0.1:0")
            .await
            .expect("bind client ctrl");
        let client_ctrl_port = client_ctrl.local_addr().expect("client ctrl addr").port();

        let sink_dyn: Arc<dyn MediaSink> = Arc::clone(&sink) as Arc<dyn MediaSink>;
        let server_metrics = Arc::clone(&metrics);
        let task = tokio::spawn(async move {
            server
                .run_with_metrics(
                    sink_dyn,
                    AudioCodec::Pcm,
                    AudioStreamParams::default(),
                    None,
                    Some(IpAddr::V4(Ipv4Addr::LOCALHOST)),
                    Some(client_ctrl_port),
                    Some(server_metrics),
                    rx,
                )
                .await
        });

        let build_rtp = |seq: u16, sample: u8| -> Vec<u8> {
            let mut rtp = vec![0x80, 0x60];
            rtp.extend_from_slice(&seq.to_be_bytes());
            rtp.extend_from_slice(&(u32::from(seq) * 480).to_be_bytes());
            rtp.extend_from_slice(&[0u8; 4]);
            rtp.push(sample);
            rtp
        };

        let server_data_addr = SocketAddr::from(([127, 0, 0, 1], data_port));
        let server_ctrl_addr = SocketAddr::from(([127, 0, 0, 1], ctrl_port));

        // Send seq 10 and wait until delivered so localhost UDP never reorders 12 ahead of 10.
        client_data
            .send_to(&build_rtp(10, 10), server_data_addr)
            .await
            .expect("send seq 10");
        for _ in 0..50 {
            if !sink.packets.lock().expect("lock").is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(sink.packets.lock().expect("lock").len(), 1);

        // Skip seq 11 and send seq 12.
        client_data
            .send_to(&build_rtp(12, 12), server_data_addr)
            .await
            .expect("send seq 12");

        // Expect RTCP NACK [0x80, 0xD5, 0x00, 0x01, 0x00, 11, 0x00, 1] on client_ctrl.
        let mut nack_buf = [0u8; 64];
        let (nack_len, _) =
            tokio::time::timeout(Duration::from_secs(2), client_ctrl.recv_from(&mut nack_buf))
                .await
                .expect("nack timeout")
                .expect("recv nack");
        assert_eq!(
            &nack_buf[..nack_len],
            &[0x80, 0xD5, 0x00, 0x01, 0x00, 11, 0x00, 1]
        );

        // Reply on control_socket with 4-byte RTCP retransmit header + RTP seq 11.
        let mut retransmit = vec![0x80, 0xD6, 0x00, 0x00];
        retransmit.extend_from_slice(&build_rtp(11, 11));
        client_ctrl
            .send_to(&retransmit, server_ctrl_addr)
            .await
            .expect("send retransmit");

        for _ in 0..50 {
            if sink.packets.lock().expect("lock").len() == 3 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        let _ = tx.send(true);
        task.await.expect("join").expect("clean exit");

        let captured = sink.packets.lock().expect("lock");
        assert_eq!(captured.len(), 3);
        assert_eq!(captured[0].data, vec![10]);
        assert_eq!(captured[1].data, vec![11]);
        assert_eq!(captured[2].data, vec![12]);
        assert_eq!(metrics.audio_received.load(Ordering::Relaxed), 3);
        assert_eq!(metrics.audio_recovered.load(Ordering::Relaxed), 1);
        assert_eq!(metrics.audio_lost.load(Ordering::Relaxed), 0);
    }
}
