//! AirPlay Mirroring protocol stack: mDNS discovery, RTSP control, crypto, timing, and video stream.

#![forbid(unsafe_code)]
#![deny(missing_docs)]

pub(crate) mod audio;
pub(crate) mod avcc;
pub(crate) mod crypto;
pub(crate) mod error;
pub(crate) mod mdns;
pub(crate) mod mirror;
pub(crate) mod quality;
pub(crate) mod rtsp;
pub(crate) mod server;
pub(crate) mod timing;

pub use audio::AudioStreamServer;
pub use avcc::{
    AvccConfig, MIRROR_HEADER_LEN, MirrorPacketHeader, MirrorPayloadType, avcc_frame_to_annex_b,
    parse_avcc_config,
};
#[cfg(feature = "fairplay")]
pub use crypto::PlayFairHandler;
#[cfg(any(test, feature = "test-utils", not(feature = "fairplay")))]
pub use crypto::StubFairPlayHandler;
pub use crypto::{
    AudioCipher, FairPlayHandler, IdentityKeyPair, MirrorCipher, PairVerifyState, derive_eaes_key,
};
pub use error::ProtocolError;
pub use mirror::MirrorStreamServer;
pub use rtsp::{
    FairPlayFactory, RtspRequest, RtspResponse, RtspServer, build_info_plist, read_rtsp_request,
};
pub use server::AirPlayServer;
pub use timing::TimingServer;

/// Waits until `rx` observes `true` or the sender is dropped.
pub(crate) async fn wait_for_shutdown(rx: &mut tokio::sync::watch::Receiver<bool>) {
    let _ = rx.wait_for(|&signaled| signaled).await;
}

/// Returns true for transient Windows/POSIX UDP socket errors that should not terminate a server loop.
pub(crate) fn is_transient_udp_error(err: &std::io::Error) -> bool {
    use std::io::ErrorKind;

    matches!(
        err.kind(),
        ErrorKind::ConnectionReset | ErrorKind::WouldBlock | ErrorKind::Interrupted
    ) || matches!(err.raw_os_error(), Some(10040 | 10054))
}
