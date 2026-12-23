//! Top-level AirPlay receiver server orchestrating mDNS discovery and RTSP control.

use std::sync::Arc;

use airplay_core::{DeviceConfig, MediaSink, VolumeControl};
use tokio::sync::watch;

use crate::ProtocolError;
use crate::crypto::IdentityKeyPair;
use crate::mdns::MdnsAdvertiser;
use crate::rtsp::{FairPlayFactory, RtspServer};

/// Runs the complete AirPlay Mirroring receiver (mDNS advertisement + RTSP control server).
pub struct AirPlayServer {
    config: DeviceConfig,
    identity: IdentityKeyPair,
    sink: Arc<dyn MediaSink>,
    fairplay_factory: Option<FairPlayFactory>,
    volume: Arc<VolumeControl>,
}

impl AirPlayServer {
    /// Creates a new [`AirPlayServer`] with a generated Ed25519 identity and custom [`MediaSink`].
    #[must_use]
    pub fn new(config: DeviceConfig, sink: Arc<dyn MediaSink>) -> Self {
        Self {
            config,
            identity: IdentityKeyPair::generate(),
            sink,
            fairplay_factory: None,
            volume: Arc::new(VolumeControl::default()),
        }
    }

    /// Overrides the FairPlay handler factory used for incoming sessions.
    #[must_use]
    pub fn with_fairplay_factory(mut self, factory: FairPlayFactory) -> Self {
        self.fairplay_factory = Some(factory);
        self
    }

    /// Attaches a shared [`VolumeControl`] synchronized with RTSP `SET_PARAMETER` / `GET_PARAMETER`.
    #[must_use]
    pub fn with_volume_control(mut self, volume: Arc<VolumeControl>) -> Self {
        self.volume = volume;
        self
    }

    /// Returns a reference to the server's [`IdentityKeyPair`].
    #[must_use]
    pub fn identity(&self) -> &IdentityKeyPair {
        &self.identity
    }

    /// Starts mDNS advertisement and the RTSP server until `shutdown_rx` signals `true`.
    pub async fn run(self, shutdown_rx: watch::Receiver<bool>) -> Result<(), ProtocolError> {
        self.config.validate()?;

        let advertiser = MdnsAdvertiser::start(&self.config, &self.identity)?;
        let rtsp =
            RtspServer::bind(self.config, self.identity, self.sink, self.fairplay_factory).await;

        let rtsp = match rtsp {
            Ok(server) => server.with_volume_control(self.volume),
            Err(err) => {
                let _ = tokio::task::spawn_blocking(move || advertiser.shutdown()).await;
                return Err(err);
            }
        };

        let run_result = rtsp.run(shutdown_rx).await;
        let mdns_result = tokio::task::spawn_blocking(move || advertiser.shutdown())
            .await
            .map_err(|err| ProtocolError::Mdns(format!("mDNS shutdown task failed: {err}")))?;

        run_result?;
        mdns_result
    }
}
