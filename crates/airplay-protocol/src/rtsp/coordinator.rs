//! Coordinated media stream lifecycle management, key caching, and link quality monitoring.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};

use airplay_core::{MediaSink, SessionEvent};
use tokio::sync::{Mutex, watch};
use tokio::task::JoinHandle;
use tracing::debug;

use crate::ProtocolError;
use crate::quality::{LinkMetrics, LinkQualityTracker};

const VERIFIED_KEYS_TTL: Duration = Duration::from_secs(60);

pub(crate) struct ManagedStream {
    shutdown_tx: watch::Sender<bool>,
    handle: JoinHandle<()>,
}

impl ManagedStream {
    pub(crate) fn new(shutdown_tx: watch::Sender<bool>, handle: JoinHandle<()>) -> Self {
        Self {
            shutdown_tx,
            handle,
        }
    }

    pub(crate) async fn stop(self) {
        let _ = self.shutdown_tx.send(true);
        let _ = self.handle.await;
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct VerifiedClientKeys {
    pub(crate) ekey: Option<[u8; 16]>,
    pub(crate) eiv: Option<[u8; 16]>,
    pub(crate) ecdh_shared: Option<[u8; 32]>,
    updated_at: Instant,
}

impl VerifiedClientKeys {
    fn new_now() -> Self {
        Self {
            ekey: None,
            eiv: None,
            ecdh_shared: None,
            updated_at: Instant::now(),
        }
    }
}

struct ActiveMediaSession {
    owner_session_id: u64,
    client_addr: SocketAddr,
    metrics: Arc<LinkMetrics>,
    timing: Option<(u16, ManagedStream)>,
    event: Option<ManagedStream>,
    audio: Option<ManagedStream>,
    mirror: Option<ManagedStream>,
    quality_monitor: Option<ManagedStream>,
}

impl ActiveMediaSession {
    fn new(
        owner_session_id: u64,
        client_addr: SocketAddr,
        metrics: Arc<LinkMetrics>,
        quality_monitor: ManagedStream,
    ) -> Self {
        Self {
            owner_session_id,
            client_addr,
            metrics,
            timing: None,
            event: None,
            audio: None,
            mirror: None,
            quality_monitor: Some(quality_monitor),
        }
    }

    async fn stop_all(self) {
        if let Some(quality_monitor) = self.quality_monitor {
            quality_monitor.stop().await;
        }
        if let Some((_, timing)) = self.timing {
            timing.stop().await;
        }
        if let Some(event) = self.event {
            event.stop().await;
        }
        if let Some(audio) = self.audio {
            audio.stop().await;
        }
        if let Some(mirror) = self.mirror {
            mirror.stop().await;
        }
    }
}

struct CoordinatorState {
    verified_keys: HashMap<IpAddr, VerifiedClientKeys>,
    active_media: Option<ActiveMediaSession>,
}

/// Coordinates per-client cryptographic keys and guarantees at most one active media session.
pub(crate) struct SessionCoordinator {
    state: Mutex<CoordinatorState>,
    sink: Arc<dyn MediaSink>,
}

impl SessionCoordinator {
    pub(crate) fn new(sink: Arc<dyn MediaSink>) -> Self {
        Self {
            state: Mutex::new(CoordinatorState {
                verified_keys: HashMap::new(),
                active_media: None,
            }),
            sink,
        }
    }

    pub(crate) fn sink(&self) -> &Arc<dyn MediaSink> {
        &self.sink
    }

    pub(crate) async fn record_verified_ecdh(&self, ip: IpAddr, secret: [u8; 32]) {
        let mut guard = self.state.lock().await;
        let entry = guard
            .verified_keys
            .entry(ip)
            .or_insert_with(VerifiedClientKeys::new_now);
        entry.ecdh_shared = Some(secret);
        entry.updated_at = Instant::now();
    }

    pub(crate) async fn record_setup_keys(
        &self,
        ip: IpAddr,
        ekey: Option<[u8; 16]>,
        eiv: Option<[u8; 16]>,
    ) {
        let mut guard = self.state.lock().await;
        let entry = guard
            .verified_keys
            .entry(ip)
            .or_insert_with(VerifiedClientKeys::new_now);
        if ekey.is_some() {
            entry.ekey = ekey;
        }
        if eiv.is_some() {
            entry.eiv = eiv;
        }
        entry.updated_at = Instant::now();
    }

    pub(crate) async fn lookup_keys(&self, ip: IpAddr) -> Option<VerifiedClientKeys> {
        let mut guard = self.state.lock().await;
        if let Some(entry) = guard.verified_keys.get(&ip) {
            if entry.updated_at.elapsed() <= VERIFIED_KEYS_TTL {
                return Some(*entry);
            }
            guard.verified_keys.remove(&ip);
        }
        None
    }

    pub(crate) async fn claim_media_session(
        &self,
        session_id: u64,
        peer: SocketAddr,
    ) -> Result<(), ProtocolError> {
        loop {
            let old_session = {
                let mut guard = self.state.lock().await;
                match guard.active_media.as_ref() {
                    Some(active) if active.owner_session_id == session_id => return Ok(()),
                    Some(_) => guard.active_media.take(),
                    None => {
                        let metrics = Arc::new(LinkMetrics::new());
                        let (qm_tx, qm_rx) = watch::channel(false);
                        let qm_metrics = Arc::clone(&metrics);
                        let qm_sink = Arc::clone(&self.sink);
                        let qm_handle = tokio::spawn(async move {
                            run_quality_monitor(qm_metrics, qm_sink, qm_rx).await;
                        });
                        guard.active_media = Some(ActiveMediaSession::new(
                            session_id,
                            peer,
                            metrics,
                            ManagedStream::new(qm_tx, qm_handle),
                        ));
                        break;
                    }
                }
            };

            if let Some(old) = old_session {
                old.stop_all().await;
                let _ = self.sink.on_event(SessionEvent::Disconnected);
            }
        }

        self.sink
            .on_event(SessionEvent::Connected { client_addr: peer })?;
        Ok(())
    }

    pub(crate) async fn active_metrics(&self, session_id: u64) -> Option<Arc<LinkMetrics>> {
        let guard = self.state.lock().await;
        guard
            .active_media
            .as_ref()
            .filter(|active| active.owner_session_id == session_id)
            .map(|active| Arc::clone(&active.metrics))
    }

    pub(crate) async fn active_timing_port(&self, session_id: u64) -> Option<u16> {
        let guard = self.state.lock().await;
        guard.active_media.as_ref().and_then(|active| {
            if active.owner_session_id == session_id {
                active.timing.as_ref().map(|(port, _)| *port)
            } else {
                None
            }
        })
    }

    pub(crate) async fn set_timing(&self, session_id: u64, port: u16, stream: ManagedStream) {
        let to_stop = {
            let mut guard = self.state.lock().await;
            match guard
                .active_media
                .as_mut()
                .filter(|a| a.owner_session_id == session_id)
            {
                Some(active) => active.timing.replace((port, stream)).map(|(_, s)| s),
                None => Some(stream),
            }
        };
        if let Some(s) = to_stop {
            s.stop().await;
        }
    }

    pub(crate) async fn take_event_before_bind(&self, session_id: u64) {
        let old = {
            let mut guard = self.state.lock().await;
            guard
                .active_media
                .as_mut()
                .filter(|a| a.owner_session_id == session_id)
                .and_then(|a| a.event.take())
        };
        if let Some(s) = old {
            s.stop().await;
        }
    }

    pub(crate) async fn set_event(&self, session_id: u64, stream: ManagedStream) {
        let to_stop = {
            let mut guard = self.state.lock().await;
            match guard
                .active_media
                .as_mut()
                .filter(|a| a.owner_session_id == session_id)
            {
                Some(active) => active.event.replace(stream),
                None => Some(stream),
            }
        };
        if let Some(s) = to_stop {
            s.stop().await;
        }
    }

    pub(crate) async fn stop_audio_before_bind(&self, session_id: u64) {
        let old = {
            let mut guard = self.state.lock().await;
            guard
                .active_media
                .as_mut()
                .filter(|a| a.owner_session_id == session_id)
                .and_then(|a| a.audio.take())
        };
        if let Some(s) = old {
            s.stop().await;
        }
    }

    pub(crate) async fn set_audio(&self, session_id: u64, stream: ManagedStream) {
        let to_stop = {
            let mut guard = self.state.lock().await;
            match guard
                .active_media
                .as_mut()
                .filter(|a| a.owner_session_id == session_id)
            {
                Some(active) => active.audio.replace(stream),
                None => Some(stream),
            }
        };
        if let Some(s) = to_stop {
            s.stop().await;
        }
    }

    pub(crate) async fn stop_mirror_before_bind(&self, session_id: u64) {
        let old = {
            let mut guard = self.state.lock().await;
            guard
                .active_media
                .as_mut()
                .filter(|a| a.owner_session_id == session_id)
                .and_then(|a| a.mirror.take())
        };
        if let Some(s) = old {
            s.stop().await;
        }
    }

    pub(crate) async fn set_mirror(&self, session_id: u64, stream: ManagedStream) {
        let to_stop = {
            let mut guard = self.state.lock().await;
            match guard
                .active_media
                .as_mut()
                .filter(|a| a.owner_session_id == session_id)
            {
                Some(active) => active.mirror.replace(stream),
                None => Some(stream),
            }
        };
        if let Some(s) = to_stop {
            s.stop().await;
        }
    }

    pub(crate) async fn teardown_streams(
        &self,
        session_id: u64,
        ip: IpAddr,
        stream_types: Option<&[u64]>,
    ) {
        if let Some(types) = stream_types
            && !types.is_empty()
        {
            let (audio, mirror) = {
                let mut guard = self.state.lock().await;
                let Some(active) = guard
                    .active_media
                    .as_mut()
                    .filter(|a| a.owner_session_id == session_id)
                else {
                    return;
                };
                let audio = if types.contains(&96) {
                    active.audio.take()
                } else {
                    None
                };
                let mirror = if types.contains(&110) {
                    active.mirror.take()
                } else {
                    None
                };
                (audio, mirror)
            };
            if let Some(s) = audio {
                s.stop().await;
            }
            if let Some(s) = mirror {
                s.stop().await;
            }
            return;
        }

        let removed = {
            let mut guard = self.state.lock().await;
            let matches = guard
                .active_media
                .as_ref()
                .is_some_and(|a| a.owner_session_id == session_id);
            if matches {
                guard.verified_keys.remove(&ip);
                guard.active_media.take()
            } else {
                None
            }
        };
        if let Some(session) = removed {
            session.stop_all().await;
            let _ = self.sink.on_event(SessionEvent::Disconnected);
        }
    }

    pub(crate) async fn on_connection_closed(&self, session_id: u64, ip: IpAddr) {
        let removed = {
            let mut guard = self.state.lock().await;
            let matches = guard
                .active_media
                .as_ref()
                .is_some_and(|a| a.owner_session_id == session_id);
            if matches {
                guard.verified_keys.remove(&ip);
                guard.active_media.take()
            } else {
                None
            }
        };
        if let Some(session) = removed {
            let client_addr = session.client_addr;
            session.stop_all().await;
            let _ = self.sink.on_event(SessionEvent::Disconnected);
            debug!(%client_addr, session_id, "cleaned up active media session on RTSP close");
        }
    }

    pub(crate) async fn shutdown_all(&self) {
        let removed = {
            let mut guard = self.state.lock().await;
            guard.verified_keys.clear();
            guard.active_media.take()
        };
        if let Some(session) = removed {
            session.stop_all().await;
            let _ = self.sink.on_event(SessionEvent::Disconnected);
        }
    }
}

async fn run_quality_monitor(
    metrics: Arc<LinkMetrics>,
    sink: Arc<dyn MediaSink>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    let mut interval = tokio::time::interval(Duration::from_secs(1));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    // Consume the immediate initial tick so the first evaluation occurs after 1 second.
    tokio::select! {
        _ = crate::wait_for_shutdown(&mut shutdown_rx) => return,
        _ = interval.tick() => {}
    }

    let mut tracker = LinkQualityTracker::new();
    let mut last_tick = Instant::now();

    loop {
        tokio::select! {
            _ = crate::wait_for_shutdown(&mut shutdown_rx) => break,
            _ = interval.tick() => {
                let now = Instant::now();
                let elapsed = now.saturating_duration_since(last_tick);
                last_tick = now;
                let (mode, video_kbps, audio_loss_pct) = tracker.evaluate(&metrics, elapsed);
                let audio_recovered = metrics.audio_recovered_count();
                if audio_recovered > 0 {
                    debug!(audio_recovered, ?mode, video_kbps, audio_loss_pct, "link quality tick");
                }
                if let Err(err) = sink.on_event(SessionEvent::LinkQuality {
                    mode,
                    video_kbps,
                    audio_loss_pct,
                }) {
                    debug!(error = %err, "failed to emit LinkQuality session event");
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use airplay_core::{AudioPacket, CoreError, VideoPacket};

    use super::*;

    struct DummySink;
    impl MediaSink for DummySink {
        fn on_video(&self, _: VideoPacket) -> Result<(), CoreError> {
            Ok(())
        }
        fn on_audio(&self, _: AudioPacket) -> Result<(), CoreError> {
            Ok(())
        }
        fn on_event(&self, _: SessionEvent) -> Result<(), CoreError> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn claim_media_session_initializes_metrics_and_cleans_up_monitor() {
        let coordinator = SessionCoordinator::new(Arc::new(DummySink));
        let peer = SocketAddr::from(([127, 0, 0, 1], 51234));
        coordinator
            .claim_media_session(7, peer)
            .await
            .expect("claim session");

        let metrics = coordinator
            .active_metrics(7)
            .await
            .expect("active metrics for owner");
        metrics.record_video_packet(1024);
        assert!(coordinator.active_metrics(8).await.is_none());

        coordinator.teardown_streams(7, peer.ip(), None).await;
        assert!(coordinator.active_metrics(7).await.is_none());
    }

    #[tokio::test]
    async fn set_stream_stops_rejected_stream_when_ownership_lost() {
        let coordinator = SessionCoordinator::new(Arc::new(DummySink));
        let (tx, mut rx) = watch::channel(false);
        let handle = tokio::spawn(async move {
            crate::wait_for_shutdown(&mut rx).await;
        });
        let stream = ManagedStream::new(tx, handle);

        // Session 99 does not own active_media; set_mirror must stop the rejected stream immediately.
        coordinator.set_mirror(99, stream).await;
        assert!(coordinator.active_metrics(99).await.is_none());
    }
}
