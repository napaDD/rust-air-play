//! Per-connection RTSP request dispatcher and stream setup handlers.

use std::net::SocketAddr;
use std::sync::Arc;

use airplay_core::{AudioCodec, AudioStreamParams, DeviceConfig, SessionEvent, VolumeControl};
use plist::{Dictionary, Value};
use tokio::io::AsyncReadExt;
use tokio::net::TcpListener;
use tokio::sync::watch;
use tokio::task::JoinSet;
use tracing::{debug, info, trace, warn};

use super::codec::{RtspRequest, RtspResponse, extract_path};
use super::coordinator::{ManagedStream, SessionCoordinator};
use super::info::{build_info_plist, encode_binary_plist};
use crate::ProtocolError;
use crate::audio::AudioStreamServer;
use crate::crypto::{AudioCipher, FairPlayHandler, IdentityKeyPair, MirrorCipher, PairVerifyState};
use crate::mirror::MirrorStreamServer;
use crate::timing::TimingServer;

pub(crate) struct RtspSession {
    pub(crate) session_id: u64,
    pub(crate) peer: SocketAddr,
    pub(crate) config: DeviceConfig,
    pub(crate) identity: IdentityKeyPair,
    pub(crate) coordinator: Arc<SessionCoordinator>,
    pub(crate) volume: Arc<VolumeControl>,
    pub(crate) pair_verify: PairVerifyState,
    pub(crate) fairplay: Box<dyn FairPlayHandler>,
    pub(crate) ekey: Option<[u8; 16]>,
    pub(crate) eiv: Option<[u8; 16]>,
}

impl RtspSession {
    pub(crate) async fn dispatch(
        &mut self,
        req: &RtspRequest,
    ) -> Result<RtspResponse, ProtocolError> {
        debug!(
            session_id = self.session_id,
            method = %req.method,
            target = %req.target,
            body_len = req.body.len(),
            "handling RTSP request"
        );
        let path = extract_path(&req.target);

        match (req.method.as_str(), path) {
            ("OPTIONS", _) => Ok(RtspResponse::ok().with_header(
                "Public",
                "ANNOUNCE, SETUP, RECORD, PAUSE, FLUSH, TEARDOWN, OPTIONS, GET_PARAMETER, SET_PARAMETER, POST, GET",
            )),
            ("GET", "/info") => self.handle_get_info(),
            ("POST", "/pair-setup") => {
                let pub_key = self.pair_verify.handle_pair_setup().to_vec();
                Ok(RtspResponse::ok().with_body("application/octet-stream", pub_key))
            }
            ("POST", "/pair-verify") => match self.pair_verify.handle_pair_verify(&req.body) {
                Ok(resp) => {
                    if let Some(secret) = self.pair_verify.shared_secret() {
                        self.coordinator
                            .record_verified_ecdh(self.peer.ip(), secret)
                            .await;
                    }
                    Ok(RtspResponse::ok().with_body("application/octet-stream", resp))
                }
                Err(err) => {
                    warn!(error = %err, "pair-verify failed");
                    Ok(RtspResponse::status(403, "Forbidden"))
                }
            },
            ("POST", "/fp-setup") => match self.fairplay.handle_fp_setup(&req.body) {
                Ok(resp) => Ok(RtspResponse::ok().with_body("application/octet-stream", resp)),
                Err(ProtocolError::FairPlayUnavailable(msg)) => {
                    warn!("{msg}");
                    Ok(RtspResponse::status(501, "Not Implemented"))
                }
                Err(err) => Err(err),
            },
            ("SETUP", _) => self.handle_setup(&req.body).await,
            ("GET_PARAMETER", _) => Ok(self.handle_get_parameter(req)),
            ("SET_PARAMETER", _) => Ok(self.handle_set_parameter(req)),
            ("RECORD", _) | ("FLUSH", _) | ("POST", "/feedback") | ("POST", "/audioMode") => {
                Ok(RtspResponse::ok())
            }
            ("TEARDOWN", _) => {
                let stream_types = parse_teardown_streams(&req.body);
                self.coordinator
                    .teardown_streams(self.session_id, self.peer.ip(), stream_types.as_deref())
                    .await;
                Ok(RtspResponse::ok())
            }
            _ => {
                warn!(method = %req.method, %path, "unsupported RTSP route");
                Ok(RtspResponse::status(404, "Not Found"))
            }
        }
    }

    fn handle_get_info(&self) -> Result<RtspResponse, ProtocolError> {
        let body = build_info_plist(&self.config, &self.identity)?;
        Ok(RtspResponse::ok().with_body("application/x-apple-binary-plist", body))
    }

    fn handle_get_parameter(&self, req: &RtspRequest) -> RtspResponse {
        let text = std::str::from_utf8(&req.body).unwrap_or("");
        let trimmed = text.trim();
        debug!(params = %trimmed, "GET_PARAMETER request");
        let wants_volume = trimmed.is_empty()
            || trimmed
                .lines()
                .any(|line| line.trim().eq_ignore_ascii_case("volume"));
        if wants_volume {
            let body = format!("volume: {:.6}\r\n", self.volume.rtsp_volume_db());
            return RtspResponse::ok().with_body("text/parameters", body.into_bytes());
        }
        RtspResponse::ok()
    }

    fn handle_set_parameter(&self, req: &RtspRequest) -> RtspResponse {
        if let Ok(text) = std::str::from_utf8(&req.body) {
            for line in text.lines() {
                if let Some((key, value)) = line.split_once(':')
                    && key.trim().eq_ignore_ascii_case("volume")
                    && let Ok(db) = value.trim().parse::<f32>()
                    && db.is_finite()
                {
                    debug!(volume_db = db, "SET_PARAMETER volume received");
                    self.volume.apply_rtsp_volume_db(db);
                    let _ = self
                        .coordinator
                        .sink()
                        .on_event(SessionEvent::VolumeChanged { volume_db: db });
                }
            }
        }
        RtspResponse::ok()
    }

    async fn effective_keys(&self) -> (Option<[u8; 16]>, Option<[u8; 16]>, Option<[u8; 32]>) {
        let cached = self.coordinator.lookup_keys(self.peer.ip()).await;
        let ekey = self.ekey.or_else(|| cached.and_then(|c| c.ekey));
        let eiv = self.eiv.or_else(|| cached.and_then(|c| c.eiv));
        let ecdh_shared = self
            .pair_verify
            .shared_secret()
            .or_else(|| cached.and_then(|c| c.ecdh_shared));
        (ekey, eiv, ecdh_shared)
    }

    async fn handle_setup(&mut self, body: &[u8]) -> Result<RtspResponse, ProtocolError> {
        let req_dict = plist::from_bytes::<Dictionary>(body)?;
        let keys: Vec<&str> = req_dict.keys().map(String::as_str).collect();
        info!(?keys, "SETUP plist received");

        let mut new_ekey = None;
        if let Some(ekey_bytes) = req_dict.get("ekey").and_then(Value::as_data) {
            match self.fairplay.decrypt_ekey(ekey_bytes) {
                Ok(key) => {
                    self.ekey = Some(key);
                    new_ekey = Some(key);
                }
                Err(ProtocolError::FairPlayUnavailable(msg)) => {
                    warn!("{msg}");
                }
                Err(err) => return Err(err),
            }
        }

        let mut new_eiv = None;
        if let Some(eiv_bytes) = req_dict.get("eiv").and_then(Value::as_data)
            && let Ok(iv) = <[u8; 16]>::try_from(eiv_bytes)
        {
            self.eiv = Some(iv);
            new_eiv = Some(iv);
        }

        if new_ekey.is_some() || new_eiv.is_some() {
            self.coordinator
                .record_setup_keys(self.peer.ip(), new_ekey, new_eiv)
                .await;
        }

        self.coordinator
            .claim_media_session(self.session_id, self.peer)
            .await?;

        if let Some(streams) = req_dict.get("streams").and_then(Value::as_array) {
            return self.handle_setup_streams(streams).await;
        }

        let timing_port = if let Some(existing_port) =
            self.coordinator.active_timing_port(self.session_id).await
        {
            existing_port
        } else {
            let timing_server = TimingServer::bind(self.config.timing_port).await?;
            let port = timing_server.local_port()?;
            let (tx, rx) = watch::channel(false);
            let peer_ip = self.peer.ip();
            let handle = tokio::spawn(async move {
                if let Err(err) = timing_server.run(Some(peer_ip), rx).await {
                    warn!(error = %err, "timing UDP task terminated with error");
                }
            });
            self.coordinator
                .set_timing(self.session_id, port, ManagedStream::new(tx, handle))
                .await;
            port
        };

        self.coordinator
            .take_event_before_bind(self.session_id)
            .await;
        let event_listener = TcpListener::bind(SocketAddr::from(([0, 0, 0, 0], 0))).await?;
        let event_port = event_listener.local_addr()?.port();
        let (event_tx, event_rx) = watch::channel(false);
        let event_handle = tokio::spawn(async move {
            run_event_channel(event_listener, event_rx).await;
        });
        self.coordinator
            .set_event(self.session_id, ManagedStream::new(event_tx, event_handle))
            .await;

        info!(
            event_port,
            timing_port, "SETUP #1 initialized event and timing ports"
        );

        let mut resp_dict = Dictionary::new();
        resp_dict.insert(String::from("eventPort"), Value::Integer(event_port.into()));
        resp_dict.insert(
            String::from("timingPort"),
            Value::Integer(timing_port.into()),
        );

        let bytes = encode_binary_plist(&Value::Dictionary(resp_dict))?;
        Ok(RtspResponse::ok().with_body("application/x-apple-binary-plist", bytes))
    }

    async fn handle_setup_streams(
        &mut self,
        streams: &[Value],
    ) -> Result<RtspResponse, ProtocolError> {
        let (ekey, eiv, ecdh_shared) = self.effective_keys().await;
        let mut resp_streams = Vec::new();
        let peer_ip = self.peer.ip();

        for item in streams {
            let Some(stream_dict) = item.as_dictionary() else {
                continue;
            };
            let stream_type = stream_dict
                .get("type")
                .and_then(Value::as_unsigned_integer)
                .unwrap_or(0);
            info!(stream_type, "SETUP stream entry");

            match stream_type {
                96 => {
                    let resp_stream = self
                        .setup_audio_stream(stream_dict, ekey, eiv, ecdh_shared, peer_ip)
                        .await?;
                    resp_streams.push(Value::Dictionary(resp_stream));
                }
                110 => {
                    let resp_stream = self
                        .setup_mirror_stream(stream_dict, ekey, ecdh_shared, peer_ip)
                        .await?;
                    resp_streams.push(Value::Dictionary(resp_stream));
                }
                other => {
                    warn!(stream_type = other, "ignoring unknown stream type in SETUP");
                }
            }
        }

        let mut resp_dict = Dictionary::new();
        resp_dict.insert(String::from("streams"), Value::Array(resp_streams));

        let bytes = encode_binary_plist(&Value::Dictionary(resp_dict))?;
        Ok(RtspResponse::ok().with_body("application/x-apple-binary-plist", bytes))
    }

    async fn setup_audio_stream(
        &self,
        stream_dict: &Dictionary,
        ekey: Option<[u8; 16]>,
        eiv: Option<[u8; 16]>,
        ecdh_shared: Option<[u8; 32]>,
        peer_ip: std::net::IpAddr,
    ) -> Result<Dictionary, ProtocolError> {
        let ct = stream_dict.get("ct").and_then(Value::as_unsigned_integer);
        let sr = stream_dict.get("sr").and_then(Value::as_unsigned_integer);
        let spf = stream_dict.get("spf").and_then(Value::as_unsigned_integer);
        let audio_format = stream_dict
            .get("audioFormat")
            .and_then(Value::as_unsigned_integer);
        let remote_control_port = stream_dict
            .get("controlPort")
            .and_then(Value::as_unsigned_integer)
            .and_then(|v| u16::try_from(v).ok());
        info!(
            ?ct,
            ?sr,
            ?spf,
            ?audio_format,
            ?remote_control_port,
            "audio stream parameters"
        );

        let codec = match ct {
            Some(1) => AudioCodec::Pcm,
            Some(2) => AudioCodec::Alac,
            Some(4) => AudioCodec::AacLc,
            Some(8) | None => AudioCodec::AacEld,
            Some(other) => {
                warn!(
                    ct = other,
                    "unknown audio codec type; defaulting to AAC-ELD"
                );
                AudioCodec::AacEld
            }
        };
        let default_spf = match codec {
            AudioCodec::Alac => 352,
            AudioCodec::AacLc => 1024,
            AudioCodec::AacEld | AudioCodec::Pcm => 480,
        };
        let params = AudioStreamParams {
            sample_rate: sr
                .and_then(|v| u32::try_from(v).ok())
                .filter(|&v| v > 0)
                .unwrap_or(44_100),
            channels: 2,
            frames_per_packet: spf
                .and_then(|v| u32::try_from(v).ok())
                .filter(|&v| v > 0)
                .unwrap_or(default_spf),
        };

        self.coordinator
            .stop_audio_before_bind(self.session_id)
            .await;
        let audio_server = AudioStreamServer::bind(self.config.audio_port).await?;
        let data_port = audio_server.data_port()?;
        let control_port = audio_server.control_port()?;
        let cipher = match (ekey, eiv) {
            (Some(key), Some(iv)) => Some(AudioCipher::from_fairplay_and_ecdh(
                &key,
                ecdh_shared.as_ref(),
                iv,
            )),
            _ => None,
        };

        let (tx, rx) = watch::channel(false);
        let sink = Arc::clone(self.coordinator.sink());
        let metrics = self.coordinator.active_metrics(self.session_id).await;
        let handle = tokio::spawn(async move {
            if let Err(err) = audio_server
                .run_with_metrics(
                    sink,
                    codec,
                    params,
                    cipher,
                    Some(peer_ip),
                    remote_control_port,
                    metrics,
                    rx,
                )
                .await
            {
                warn!(error = %err, "audio stream task terminated with error");
            }
        });
        self.coordinator
            .set_audio(self.session_id, ManagedStream::new(tx, handle))
            .await;

        let mut resp_stream = Dictionary::new();
        resp_stream.insert(String::from("type"), Value::Integer(96.into()));
        resp_stream.insert(String::from("dataPort"), Value::Integer(data_port.into()));
        resp_stream.insert(
            String::from("controlPort"),
            Value::Integer(control_port.into()),
        );
        Ok(resp_stream)
    }

    async fn setup_mirror_stream(
        &self,
        stream_dict: &Dictionary,
        ekey: Option<[u8; 16]>,
        ecdh_shared: Option<[u8; 32]>,
        peer_ip: std::net::IpAddr,
    ) -> Result<Dictionary, ProtocolError> {
        let stream_connection_id = stream_dict.get("streamConnectionID").and_then(|v| {
            v.as_unsigned_integer()
                .or_else(|| v.as_signed_integer().map(|n| n as u64))
        });

        self.coordinator
            .stop_mirror_before_bind(self.session_id)
            .await;
        let mirror_server = MirrorStreamServer::bind(self.config.mirror_port).await?;
        let data_port = mirror_server.local_port()?;
        let cipher = match (ekey, stream_connection_id) {
            (Some(key), Some(conn_id)) => Some(MirrorCipher::from_fairplay_and_ecdh(
                &key,
                ecdh_shared.as_ref(),
                conn_id,
            )?),
            (Some(key), None) => Some(MirrorCipher::from_fairplay_and_ecdh(
                &key,
                ecdh_shared.as_ref(),
                0,
            )?),
            (None, _) => None,
        };

        let (tx, rx) = watch::channel(false);
        let sink = Arc::clone(self.coordinator.sink());
        let metrics = self.coordinator.active_metrics(self.session_id).await;
        let handle = tokio::spawn(async move {
            if let Err(err) = mirror_server
                .run_with_metrics(sink, cipher, Some(peer_ip), metrics, rx)
                .await
            {
                warn!(error = %err, "mirror stream task terminated with error");
            }
        });
        self.coordinator
            .set_mirror(self.session_id, ManagedStream::new(tx, handle))
            .await;

        let mut resp_stream = Dictionary::new();
        resp_stream.insert(String::from("type"), Value::Integer(110.into()));
        resp_stream.insert(String::from("dataPort"), Value::Integer(data_port.into()));
        Ok(resp_stream)
    }
}

fn parse_teardown_streams(body: &[u8]) -> Option<Vec<u64>> {
    if body.is_empty() {
        return None;
    }
    let dict = plist::from_bytes::<Dictionary>(body).ok()?;
    let streams = dict.get("streams").and_then(Value::as_array)?;
    let types: Vec<u64> = streams
        .iter()
        .filter_map(|item| item.as_dictionary()?.get("type")?.as_unsigned_integer())
        .collect();
    Some(types)
}

async fn run_event_channel(listener: TcpListener, mut shutdown_rx: watch::Receiver<bool>) {
    let mut clients = JoinSet::new();

    loop {
        while clients.try_join_next().is_some() {}

        tokio::select! {
            _ = crate::wait_for_shutdown(&mut shutdown_rx) => {
                break;
            }
            accepted = listener.accept() => {
                let Ok((mut stream, peer)) = accepted else {
                    break;
                };
                debug!(%peer, "event channel client connected");
                let mut conn_shutdown = shutdown_rx.clone();
                clients.spawn(async move {
                    let mut buf = [0u8; 1024];
                    loop {
                        tokio::select! {
                            _ = crate::wait_for_shutdown(&mut conn_shutdown) => {
                                break;
                            }
                            read_res = stream.read(&mut buf) => {
                                match read_res {
                                    Ok(0) | Err(_) => break,
                                    Ok(n) => {
                                        trace!(%peer, bytes = n, "received bytes on event channel");
                                    }
                                }
                            }
                        }
                    }
                });
            }
        }
    }

    clients.shutdown().await;
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Mutex;

    use airplay_core::{AudioPacket, CoreError, MediaSink, VideoPacket};

    use super::*;

    #[derive(Default)]
    struct EventSink {
        events: Mutex<Vec<SessionEvent>>,
    }

    impl MediaSink for EventSink {
        fn on_video(&self, _: VideoPacket) -> Result<(), CoreError> {
            Ok(())
        }
        fn on_audio(&self, _: AudioPacket) -> Result<(), CoreError> {
            Ok(())
        }
        fn on_event(&self, event: SessionEvent) -> Result<(), CoreError> {
            self.events.lock().expect("lock").push(event);
            Ok(())
        }
    }

    fn make_session(sink: Arc<dyn MediaSink>, volume: Arc<VolumeControl>) -> RtspSession {
        let cfg = DeviceConfig::default();
        let identity = IdentityKeyPair::generate();
        RtspSession {
            session_id: 1,
            peer: SocketAddr::from(([127, 0, 0, 1], 50000)),
            config: cfg,
            identity: identity.clone(),
            coordinator: Arc::new(SessionCoordinator::new(sink)),
            volume,
            pair_verify: PairVerifyState::new(identity),
            fairplay: Box::new(crate::crypto::StubFairPlayHandler),
            ekey: None,
            eiv: None,
        }
    }

    #[test]
    fn get_and_set_parameter_volume_round_trip_and_emit_event() {
        let sink = Arc::new(EventSink::default());
        let volume = Arc::new(VolumeControl::default());
        let session = make_session(Arc::clone(&sink) as Arc<dyn MediaSink>, Arc::clone(&volume));

        let get_req = RtspRequest {
            method: String::from("GET_PARAMETER"),
            target: String::from("rtsp://127.0.0.1/1"),
            version: String::from("RTSP/1.0"),
            headers: HashMap::new(),
            body: b"volume\r\n".to_vec(),
        };
        let resp = session.handle_get_parameter(&get_req);
        assert_eq!(resp.status_code, 200);
        assert_eq!(resp.body, b"volume: 0.000000\r\n");
        assert!(
            resp.headers
                .iter()
                .any(|(k, v)| k == "Content-Type" && v == "text/parameters")
        );

        let set_req = RtspRequest {
            method: String::from("SET_PARAMETER"),
            target: String::from("rtsp://127.0.0.1/1"),
            version: String::from("RTSP/1.0"),
            headers: HashMap::from([(
                String::from("content-type"),
                String::from("text/parameters"),
            )]),
            body: b"Volume: -15.000000\r\n".to_vec(),
        };
        let set_resp = session.handle_set_parameter(&set_req);
        assert_eq!(set_resp.status_code, 200);
        assert!((volume.volume() - 0.5).abs() < 1e-6);
        assert!(!volume.is_muted());

        let get_after = session.handle_get_parameter(&get_req);
        assert_eq!(get_after.body, b"volume: -15.000000\r\n");

        let mute_req = RtspRequest {
            method: String::from("SET_PARAMETER"),
            target: String::from("rtsp://127.0.0.1/1"),
            version: String::from("RTSP/1.0"),
            headers: HashMap::new(),
            body: b"volume: -144.000000\r\n".to_vec(),
        };
        let _ = session.handle_set_parameter(&mute_req);
        assert!(volume.is_muted());
        assert!((volume.volume() - 0.5).abs() < 1e-6);

        let get_muted = session.handle_get_parameter(&get_req);
        assert_eq!(get_muted.body, b"volume: -144.000000\r\n");

        let events = sink.events.lock().expect("lock");
        assert_eq!(
            events.as_slice(),
            &[
                SessionEvent::VolumeChanged { volume_db: -15.0 },
                SessionEvent::VolumeChanged { volume_db: -144.0 },
            ]
        );
    }

    #[test]
    fn parse_teardown_streams_extracts_stream_types() {
        let mut s = Dictionary::new();
        s.insert(String::from("type"), Value::Integer(96.into()));
        let mut root = Dictionary::new();
        root.insert(
            String::from("streams"),
            Value::Array(vec![Value::Dictionary(s)]),
        );
        let bytes = encode_binary_plist(&Value::Dictionary(root)).expect("encode");
        assert_eq!(parse_teardown_streams(&bytes), Some(vec![96]));
        assert_eq!(parse_teardown_streams(&[]), None);
    }
}
