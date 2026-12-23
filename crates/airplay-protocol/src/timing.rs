//! UDP NTP-like timing synchronization server for AirPlay sessions.

use std::net::{IpAddr, SocketAddr};
use std::time::{SystemTime, UNIX_EPOCH};

use tokio::net::UdpSocket;
use tokio::sync::watch;
use tracing::{debug, trace};

use crate::ProtocolError;

const NTP_UNIX_EPOCH_OFFSET_SECS: u64 = 2_208_988_800;

/// Responds to AirPlay sender timing requests (`0x80 0xD2` -> `0x80 0xD3`).
pub struct TimingServer {
    socket: UdpSocket,
}

impl TimingServer {
    /// Binds a UDP socket for timing synchronization on `0.0.0.0:<port>`.
    pub async fn bind(port: u16) -> Result<Self, ProtocolError> {
        let addr = SocketAddr::from(([0, 0, 0, 0], port));
        let socket = UdpSocket::bind(addr).await?;
        debug!(local_addr = %socket.local_addr()?, "timing UDP server bound");
        Ok(Self { socket })
    }

    /// Returns the actual bound UDP port.
    pub fn local_port(&self) -> Result<u16, ProtocolError> {
        Ok(self.socket.local_addr()?.port())
    }

    /// Serves timing responses until `shutdown_rx` becomes `true`.
    pub async fn run(
        self,
        expected_peer: Option<IpAddr>,
        mut shutdown_rx: watch::Receiver<bool>,
    ) -> Result<(), ProtocolError> {
        let mut buf = [0u8; 512];

        loop {
            tokio::select! {
                _ = crate::wait_for_shutdown(&mut shutdown_rx) => {
                    break;
                }
                recv = self.socket.recv_from(&mut buf) => {
                    let (len, peer) = match recv {
                        Ok(res) => res,
                        Err(err) if crate::is_transient_udp_error(&err) => {
                            debug!(error = %err, "ignoring transient timing UDP recv error");
                            continue;
                        }
                        Err(err) => return Err(err.into()),
                    };
                    if let Some(expected_ip) = expected_peer
                        && peer.ip() != expected_ip
                    {
                        continue;
                    }
                    if len >= 32 && buf[1] == 0xD2 {
                        let resp = build_timing_response(&buf[..len]);
                        match self.socket.send_to(&resp, peer).await {
                            Ok(_) => trace!(%peer, "sent timing sync response"),
                            Err(err) if crate::is_transient_udp_error(&err) => {
                                debug!(%peer, error = %err, "ignoring transient timing UDP send error");
                            }
                            Err(err) => return Err(err.into()),
                        }
                    }
                }
            }
        }

        Ok(())
    }
}

fn build_timing_response(request: &[u8]) -> [u8; 32] {
    let mut resp = [0u8; 32];
    resp[0] = 0x80;
    resp[1] = 0xD3;
    resp[2..4].copy_from_slice(&request[2..4]);
    resp[8..16].copy_from_slice(&request[24..32]);

    let now_ntp = current_ntp_timestamp().to_be_bytes();
    resp[16..24].copy_from_slice(&now_ntp);
    resp[24..32].copy_from_slice(&now_ntp);
    resp
}

fn current_ntp_timestamp() -> u64 {
    let duration = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let ntp_secs = duration
        .as_secs()
        .saturating_add(NTP_UNIX_EPOCH_OFFSET_SECS);
    let ntp_frac = (u64::from(duration.subsec_nanos()) << 32) / 1_000_000_000;
    (ntp_secs << 32) | ntp_frac
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_timing_response_copies_sequence_and_originate_timestamp() {
        let mut req = [0u8; 32];
        req[0] = 0x80;
        req[1] = 0xD2;
        req[2..4].copy_from_slice(&[0x00, 0x07]);
        req[24..32].copy_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8]);

        let resp = build_timing_response(&req);
        assert_eq!(resp[0], 0x80);
        assert_eq!(resp[1], 0xD3);
        assert_eq!(&resp[2..4], &[0x00, 0x07]);
        assert_eq!(&resp[8..16], &[1, 2, 3, 4, 5, 6, 7, 8]);
    }
}
