//! RTSP / HTTP control server for Legacy AirPlay Mirroring.

pub(crate) mod codec;
pub(crate) mod coordinator;
pub(crate) mod info;
pub(crate) mod session;

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use airplay_core::{DeviceConfig, MediaSink, VolumeControl};
use bytes::BytesMut;
use tokio::io::AsyncWriteExt;
use tokio::net::{TcpListener, TcpSocket, TcpStream};
use tokio::sync::watch;
use tokio::task::JoinSet;
use tracing::{info, warn};

pub use codec::{RtspRequest, RtspResponse, read_rtsp_request};
pub use info::build_info_plist;

use self::coordinator::SessionCoordinator;
use self::session::RtspSession;
use crate::ProtocolError;
use crate::crypto::{FairPlayHandler, IdentityKeyPair, PairVerifyState};

const WRITE_TIMEOUT: Duration = Duration::from_secs(20);

/// Factory creating a per-connection [`FairPlayHandler`].
pub type FairPlayFactory = Arc<dyn Fn() -> Box<dyn FairPlayHandler> + Send + Sync>;

fn default_fairplay_factory() -> FairPlayFactory {
    #[cfg(feature = "fairplay")]
    {
        Arc::new(|| Box::new(crate::crypto::PlayFairHandler::new()))
    }
    #[cfg(not(feature = "fairplay"))]
    {
        Arc::new(|| Box::new(crate::crypto::StubFairPlayHandler))
    }
}

/// RTSP control server accepting incoming AirPlay Mirroring sessions.
pub struct RtspServer {
    listener: TcpListener,
    config: DeviceConfig,
    identity: IdentityKeyPair,
    coordinator: Arc<SessionCoordinator>,
    fairplay_factory: FairPlayFactory,
    volume: Arc<VolumeControl>,
}

impl RtspServer {
    /// Binds the RTSP listener on `0.0.0.0:<config.rtsp_port>`.
    pub async fn bind(
        config: DeviceConfig,
        identity: IdentityKeyPair,
        sink: Arc<dyn MediaSink>,
        fairplay_factory: Option<FairPlayFactory>,
    ) -> Result<Self, ProtocolError> {
        let addr = SocketAddr::from(([0, 0, 0, 0], config.rtsp_port));
        let socket = TcpSocket::new_v4()?;
        let _ = socket.set_reuseaddr(true);
        let _ = socket.set_keepalive(true);
        socket.bind(addr)?;
        let listener = socket.listen(16)?;
        let fairplay_factory = fairplay_factory.unwrap_or_else(default_fairplay_factory);

        info!(local_addr = %listener.local_addr()?, "RTSP control server listening");
        Ok(Self {
            listener,
            config,
            identity,
            coordinator: Arc::new(SessionCoordinator::new(sink)),
            fairplay_factory,
            volume: Arc::new(VolumeControl::default()),
        })
    }

    /// Attaches a shared [`VolumeControl`] synchronized with RTSP `SET_PARAMETER` / `GET_PARAMETER`.
    #[must_use]
    pub fn with_volume_control(mut self, volume: Arc<VolumeControl>) -> Self {
        self.volume = volume;
        self
    }

    /// Returns the actual bound RTSP TCP port.
    pub fn local_port(&self) -> Result<u16, ProtocolError> {
        Ok(self.listener.local_addr()?.port())
    }

    /// Accepts RTSP connections until `shutdown_rx` signals `true`.
    pub async fn run(self, mut shutdown_rx: watch::Receiver<bool>) -> Result<(), ProtocolError> {
        let mut active_tasks = JoinSet::new();
        let mut next_session_id = 1u64;

        loop {
            while active_tasks.try_join_next().is_some() {}

            tokio::select! {
                _ = crate::wait_for_shutdown(&mut shutdown_rx) => {
                    break;
                }
                accepted = self.listener.accept() => {
                    let (stream, peer) = accepted?;
                    let session_id = next_session_id;
                    next_session_id = next_session_id.wrapping_add(1);

                    info!(%peer, session_id, "RTSP client connected");
                    let session = RtspSession {
                        session_id,
                        peer,
                        config: self.config.clone(),
                        identity: self.identity.clone(),
                        coordinator: Arc::clone(&self.coordinator),
                        volume: Arc::clone(&self.volume),
                        pair_verify: PairVerifyState::new(self.identity.clone()),
                        fairplay: (self.fairplay_factory)(),
                        ekey: None,
                        eiv: None,
                    };
                    let conn_shutdown = shutdown_rx.clone();
                    active_tasks.spawn(async move {
                        if let Err(err) = handle_rtsp_connection(stream, peer, session, conn_shutdown).await {
                            warn!(%peer, error = %err, "RTSP connection ended with error");
                        }
                    });
                }
            }
        }

        while active_tasks.join_next().await.is_some() {}
        self.coordinator.shutdown_all().await;
        Ok(())
    }
}

async fn handle_rtsp_connection(
    mut stream: TcpStream,
    peer: SocketAddr,
    mut session: RtspSession,
    mut shutdown_rx: watch::Receiver<bool>,
) -> Result<(), ProtocolError> {
    let _ = stream.set_nodelay(true);
    let mut buf = BytesMut::with_capacity(4096);

    let result: Result<(), ProtocolError> = loop {
        let maybe_req = tokio::select! {
            _ = crate::wait_for_shutdown(&mut shutdown_rx) => {
                break Ok(());
            }
            req = read_rtsp_request(&mut stream, &mut buf) => match req {
                Ok(parsed) => parsed,
                Err(err) => break Err(err),
            },
        };

        let Some(req) = maybe_req else {
            break Ok(());
        };

        let cseq = req.headers.get("cseq").map(String::as_str);
        let resp = match session.dispatch(&req).await {
            Ok(resp) => resp,
            Err(err) => break Err(err),
        };
        let wire = resp.to_bytes(&req.version, cseq);

        let write_outcome = tokio::select! {
            _ = crate::wait_for_shutdown(&mut shutdown_rx) => {
                break Ok(());
            }
            res = tokio::time::timeout(WRITE_TIMEOUT, stream.write_all(&wire)) => res,
        };
        match write_outcome {
            Ok(Ok(())) => {}
            Ok(Err(err)) => break Err(err.into()),
            Err(_) => {
                break Err(ProtocolError::InvalidRtsp(String::from(
                    "RTSP response write timed out",
                )));
            }
        }
    };

    session
        .coordinator
        .on_connection_closed(session.session_id, peer.ip())
        .await;
    info!(%peer, session_id = session.session_id, "RTSP client disconnected");
    result
}
