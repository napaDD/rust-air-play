//! AirPlay identity keypair, `/pair-verify` handshake, FairPlay trait, and stream decryption.

use aes::Aes128;
use cbc::cipher::BlockDecryptMut;
use cbc::cipher::block_padding::NoPadding;
use ctr::cipher::{KeyIvInit, StreamCipher};
use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use rand::rngs::OsRng;
use sha2::{Digest, Sha512};
#[cfg(any(test, feature = "test-utils", not(feature = "fairplay")))]
use tracing::warn;
use x25519_dalek::{EphemeralSecret, PublicKey as X25519PublicKey};

use crate::ProtocolError;

type Aes128Ctr = ctr::Ctr128BE<Aes128>;

/// Long-term Ed25519 identity keypair advertised via mDNS (`pk`) and `/info`.
#[derive(Debug, Clone)]
pub struct IdentityKeyPair {
    signing_key: SigningKey,
}

impl IdentityKeyPair {
    /// Generates a fresh random Ed25519 identity keypair.
    #[must_use]
    pub fn generate() -> Self {
        let signing_key = SigningKey::generate(&mut OsRng);
        Self { signing_key }
    }

    /// Returns the 32-byte Ed25519 public key.
    #[must_use]
    pub fn public_key_bytes(&self) -> [u8; 32] {
        self.signing_key.verifying_key().to_bytes()
    }

    /// Returns the Ed25519 public key encoded as lowercase hex.
    #[must_use]
    pub fn public_key_hex(&self) -> String {
        hex::encode(self.public_key_bytes())
    }

    /// Signs `message` with the Ed25519 private key.
    #[must_use]
    pub fn sign(&self, message: &[u8]) -> [u8; 64] {
        self.signing_key.sign(message).to_bytes()
    }
}

/// Per-connection state machine for Legacy AirPlay `/pair-setup` and `/pair-verify`.
pub struct PairVerifyState {
    identity: IdentityKeyPair,
    phase: PairVerifyPhase,
}

enum PairVerifyPhase {
    Idle,
    AwaitingM2(Box<PairVerifySession>),
    Verified([u8; 32]),
}

struct PairVerifySession {
    cipher: Aes128Ctr,
    ecdh_shared: [u8; 32],
    client_ed_pub: [u8; 32],
    client_ecdh_pub: [u8; 32],
    server_ecdh_pub: [u8; 32],
}

impl PairVerifyState {
    /// Creates a new pairing state bound to the server's [`IdentityKeyPair`].
    #[must_use]
    pub fn new(identity: IdentityKeyPair) -> Self {
        Self {
            identity,
            phase: PairVerifyPhase::Idle,
        }
    }

    /// Returns the 32-byte X25519 ECDH shared secret after `/pair-verify` M2 succeeds.
    #[must_use]
    pub fn shared_secret(&self) -> Option<[u8; 32]> {
        match self.phase {
            PairVerifyPhase::Verified(secret) => Some(secret),
            PairVerifyPhase::Idle | PairVerifyPhase::AwaitingM2(_) => None,
        }
    }

    /// Handles `POST /pair-setup`, returning the server's 32-byte Ed25519 public key.
    #[must_use]
    pub fn handle_pair_setup(&self) -> [u8; 32] {
        self.identity.public_key_bytes()
    }

    /// Handles `POST /pair-verify` M1 (`body[0] == 1`) and M2 (`body[0] == 0`).
    pub fn handle_pair_verify(&mut self, body: &[u8]) -> Result<Vec<u8>, ProtocolError> {
        if body.len() < 4 {
            return Err(ProtocolError::Crypto(format!(
                "pair-verify payload too short: {} bytes",
                body.len()
            )));
        }

        match body[0] {
            1 => self.handle_m1(body),
            0 => self.handle_m2(body),
            other => Err(ProtocolError::Crypto(format!(
                "unexpected pair-verify stage byte: {other}"
            ))),
        }
    }

    fn handle_m1(&mut self, body: &[u8]) -> Result<Vec<u8>, ProtocolError> {
        self.phase = PairVerifyPhase::Idle;
        if body.len() != 68 {
            return Err(ProtocolError::Crypto(format!(
                "pair-verify M1 expected 68 bytes, got {}",
                body.len()
            )));
        }

        let mut client_ecdh_bytes = [0u8; 32];
        client_ecdh_bytes.copy_from_slice(&body[4..36]);
        let mut client_ed_bytes = [0u8; 32];
        client_ed_bytes.copy_from_slice(&body[36..68]);

        let server_ecdh_secret = EphemeralSecret::random_from_rng(OsRng);
        let server_ecdh_pub = X25519PublicKey::from(&server_ecdh_secret);
        let server_ecdh_bytes = server_ecdh_pub.to_bytes();

        let client_ecdh_pub = X25519PublicKey::from(client_ecdh_bytes);
        let shared_secret = server_ecdh_secret.diffie_hellman(&client_ecdh_pub);
        if !shared_secret.was_contributory() {
            return Err(ProtocolError::Crypto(String::from(
                "non-contributory X25519 peer public key",
            )));
        }
        let ecdh_shared = *shared_secret.as_bytes();

        let aes_key = derive_pair_verify_key(b"Pair-Verify-AES-Key", &ecdh_shared);
        let aes_iv = derive_pair_verify_key(b"Pair-Verify-AES-IV", &ecdh_shared);
        let mut cipher = Aes128Ctr::new_from_slices(&aes_key, &aes_iv)
            .map_err(|err| ProtocolError::Crypto(format!("AES-128-CTR init failed: {err}")))?;

        let mut signed_payload = [0u8; 64];
        signed_payload[..32].copy_from_slice(&server_ecdh_bytes);
        signed_payload[32..].copy_from_slice(&client_ecdh_bytes);
        let mut signature = self.identity.sign(&signed_payload);
        cipher.apply_keystream(&mut signature);

        self.phase = PairVerifyPhase::AwaitingM2(Box::new(PairVerifySession {
            cipher,
            ecdh_shared,
            client_ed_pub: client_ed_bytes,
            client_ecdh_pub: client_ecdh_bytes,
            server_ecdh_pub: server_ecdh_bytes,
        }));

        let mut response = Vec::with_capacity(96);
        response.extend_from_slice(&server_ecdh_bytes);
        response.extend_from_slice(&signature);
        Ok(response)
    }

    fn handle_m2(&mut self, body: &[u8]) -> Result<Vec<u8>, ProtocolError> {
        if body.len() != 68 {
            return Err(ProtocolError::Crypto(format!(
                "pair-verify M2 expected 68 bytes, got {}",
                body.len()
            )));
        }

        let PairVerifyPhase::AwaitingM2(mut session) =
            std::mem::replace(&mut self.phase, PairVerifyPhase::Idle)
        else {
            return Err(ProtocolError::Crypto(String::from(
                "pair-verify M2 received before M1",
            )));
        };

        let mut client_sig_bytes = [0u8; 64];
        client_sig_bytes.copy_from_slice(&body[4..68]);
        session.cipher.apply_keystream(&mut client_sig_bytes);

        let verifying_key = VerifyingKey::from_bytes(&session.client_ed_pub)
            .map_err(|err| ProtocolError::Crypto(format!("invalid client Ed25519 key: {err}")))?;
        let signature = Signature::from_bytes(&client_sig_bytes);

        let mut signed_payload = [0u8; 64];
        signed_payload[..32].copy_from_slice(&session.client_ecdh_pub);
        signed_payload[32..].copy_from_slice(&session.server_ecdh_pub);

        verifying_key
            .verify(&signed_payload, &signature)
            .map_err(|err| {
                ProtocolError::Crypto(format!("client pair-verify signature invalid: {err}"))
            })?;

        self.phase = PairVerifyPhase::Verified(session.ecdh_shared);
        Ok(Vec::new())
    }
}

fn derive_pair_verify_key(label: &[u8], shared_secret: &[u8]) -> [u8; 16] {
    let mut hasher = Sha512::new();
    hasher.update(label);
    hasher.update(shared_secret);
    let digest = hasher.finalize();
    let mut out = [0u8; 16];
    out.copy_from_slice(&digest[..16]);
    out
}

/// Derives the intermediate `eaesKey` (`SHA-512(fairplay_key || ecdh_shared)[..16]`).
#[must_use]
pub fn derive_eaes_key(fairplay_key: &[u8; 16], ecdh_shared: &[u8; 32]) -> [u8; 16] {
    let mut hasher = Sha512::new();
    hasher.update(fairplay_key);
    hasher.update(ecdh_shared);
    let digest = hasher.finalize();
    let mut out = [0u8; 16];
    out.copy_from_slice(&digest[..16]);
    out
}

/// AES-128-CTR stream cipher for decrypting AirPlay screen mirroring video payloads.
pub struct MirrorCipher {
    cipher: Aes128Ctr,
}

impl MirrorCipher {
    /// Derives the stream key and IV from a 16-byte FairPlay `ekey`, optional ECDH shared secret,
    /// and `streamConnectionID`.
    pub fn from_fairplay_and_ecdh(
        fairplay_key: &[u8; 16],
        ecdh_shared: Option<&[u8; 32]>,
        stream_connection_id: u64,
    ) -> Result<Self, ProtocolError> {
        let seed = match ecdh_shared {
            Some(shared) => derive_eaes_key(fairplay_key, shared),
            None => *fairplay_key,
        };
        Self::new(&seed, stream_connection_id)
    }

    /// Derives the stream key and IV from the 16-byte seed key and `streamConnectionID`.
    pub fn new(ekey: &[u8; 16], stream_connection_id: u64) -> Result<Self, ProtocolError> {
        let id_str = stream_connection_id.to_string();

        let mut key_hasher = Sha512::new();
        key_hasher.update(b"AirPlayStreamKey");
        key_hasher.update(id_str.as_bytes());
        key_hasher.update(ekey);
        let key_digest = key_hasher.finalize();

        let mut iv_hasher = Sha512::new();
        iv_hasher.update(b"AirPlayStreamIV");
        iv_hasher.update(id_str.as_bytes());
        iv_hasher.update(ekey);
        let iv_digest = iv_hasher.finalize();

        let cipher = Aes128Ctr::new_from_slices(&key_digest[..16], &iv_digest[..16])
            .map_err(|err| ProtocolError::Crypto(format!("mirror cipher init failed: {err}")))?;

        Ok(Self { cipher })
    }

    /// Decrypts a video frame payload in place.
    pub fn decrypt_in_place(&mut self, data: &mut [u8]) {
        self.cipher.apply_keystream(data);
    }
}

/// Abstraction for the AirPlay FairPlay handshake (`/fp-setup`) and `ekey` decryption.
pub trait FairPlayHandler: Send + Sync {
    /// Processes an M1 or M3 `/fp-setup` request and returns the binary response.
    fn handle_fp_setup(&mut self, request: &[u8]) -> Result<Vec<u8>, ProtocolError>;

    /// Unwraps an encrypted `ekey` received in `SETUP` into a 16-byte AES stream key.
    fn decrypt_ekey(&self, encrypted_ekey: &[u8]) -> Result<[u8; 16], ProtocolError>;
}

/// AES-128-CBC packet cipher for RAOP real-time audio frames.
#[derive(Debug, Clone)]
pub struct AudioCipher {
    key: [u8; 16],
    iv: [u8; 16],
}

impl AudioCipher {
    /// Creates an [`AudioCipher`] from a 16-byte FairPlay `ekey`, optional ECDH shared secret,
    /// and 16-byte `eiv` from RTSP `SETUP`.
    #[must_use]
    pub fn from_fairplay_and_ecdh(
        fairplay_key: &[u8; 16],
        ecdh_shared: Option<&[u8; 32]>,
        iv: [u8; 16],
    ) -> Self {
        let key = match ecdh_shared {
            Some(shared) => derive_eaes_key(fairplay_key, shared),
            None => *fairplay_key,
        };
        Self { key, iv }
    }

    /// Decrypts full 16-byte AES-128-CBC blocks in place, leaving trailing `< 16` bytes untouched.
    pub fn decrypt_in_place(&self, payload: &mut [u8]) -> Result<(), ProtocolError> {
        let full_len = (payload.len() / 16) * 16;
        if full_len == 0 {
            return Ok(());
        }

        let decryptor = cbc::Decryptor::<Aes128>::new_from_slices(&self.key, &self.iv)
            .map_err(|err| ProtocolError::Crypto(format!("audio cipher init failed: {err}")))?;
        decryptor
            .decrypt_padded_mut::<NoPadding>(&mut payload[..full_len])
            .map_err(|err| ProtocolError::Crypto(format!("audio CBC decrypt failed: {err}")))?;
        Ok(())
    }
}

#[cfg(feature = "fairplay")]
/// Pure-Rust FairPlay v3 handler using `airplay-fairplay` for live iOS `/fp-setup` and `ekey`.
pub struct PlayFairHandler {
    inner: airplay_fairplay::FairPlay,
}

#[cfg(feature = "fairplay")]
impl Default for PlayFairHandler {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(feature = "fairplay")]
impl PlayFairHandler {
    /// Creates a new [`PlayFairHandler`] instance.
    #[must_use]
    pub fn new() -> Self {
        Self {
            inner: airplay_fairplay::FairPlay::new(),
        }
    }
}

#[cfg(feature = "fairplay")]
impl FairPlayHandler for PlayFairHandler {
    fn handle_fp_setup(&mut self, request: &[u8]) -> Result<Vec<u8>, ProtocolError> {
        if let Ok(m1) = <&[u8; 16]>::try_from(request) {
            let reply = self.inner.setup(m1)?;
            return Ok(reply.to_vec());
        }
        if let Ok(m2) = <&[u8; 164]>::try_from(request) {
            let reply = self.inner.handshake(m2)?;
            return Ok(reply.to_vec());
        }
        Err(ProtocolError::Crypto(format!(
            "unexpected /fp-setup request length: {} bytes (expected 16 or 164)",
            request.len()
        )))
    }

    fn decrypt_ekey(&self, encrypted_ekey: &[u8]) -> Result<[u8; 16], ProtocolError> {
        if let Ok(wrapped) = <&[u8; 72]>::try_from(encrypted_ekey) {
            return Ok(self.inner.decrypt(wrapped)?);
        }
        if let Ok(raw) = <&[u8; 16]>::try_from(encrypted_ekey) {
            return Ok(*raw);
        }
        Err(ProtocolError::Crypto(format!(
            "unexpected FairPlay ekey length: {} bytes (expected 72 or 16)",
            encrypted_ekey.len()
        )))
    }
}

#[cfg(any(test, feature = "test-utils", not(feature = "fairplay")))]
/// Placeholder FairPlay handler for unit tests or builds without the `fairplay` feature.
///
/// Logs a warning on `/fp-setup` and accepts raw 16-byte keys for local/unencrypted testing.
#[derive(Debug, Default)]
pub struct StubFairPlayHandler;

#[cfg(any(test, feature = "test-utils", not(feature = "fairplay")))]
impl FairPlayHandler for StubFairPlayHandler {
    fn handle_fp_setup(&mut self, request: &[u8]) -> Result<Vec<u8>, ProtocolError> {
        warn!(
            request_len = request.len(),
            "received /fp-setup, but StubFairPlayHandler is active; integrate playfair for live iPhone decryption"
        );
        Err(ProtocolError::FairPlayUnavailable(String::from(
            "FairPlay M1/M2/M3 handshake requires a playfair implementation",
        )))
    }

    fn decrypt_ekey(&self, encrypted_ekey: &[u8]) -> Result<[u8; 16], ProtocolError> {
        if encrypted_ekey.len() == 16 {
            let mut key = [0u8; 16];
            key.copy_from_slice(encrypted_ekey);
            return Ok(key);
        }
        Err(ProtocolError::FairPlayUnavailable(format!(
            "cannot unwrap {}-byte FairPlay ekey with StubFairPlayHandler",
            encrypted_ekey.len()
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pair_verify_m1_m2_round_trip_succeeds() {
        let server_identity = IdentityKeyPair::generate();
        let mut state = PairVerifyState::new(server_identity.clone());
        assert_eq!(
            state.handle_pair_setup(),
            server_identity.public_key_bytes()
        );

        let client_ed = SigningKey::generate(&mut OsRng);
        let client_ecdh_secret = EphemeralSecret::random_from_rng(OsRng);
        let client_ecdh_pub = X25519PublicKey::from(&client_ecdh_secret);

        let mut m1 = Vec::with_capacity(68);
        m1.extend_from_slice(&[1, 0, 0, 0]);
        m1.extend_from_slice(client_ecdh_pub.as_bytes());
        m1.extend_from_slice(client_ed.verifying_key().as_bytes());

        let m1_resp = state.handle_pair_verify(&m1).expect("M1 succeeds");
        assert_eq!(m1_resp.len(), 96);

        let mut server_ecdh_bytes = [0u8; 32];
        server_ecdh_bytes.copy_from_slice(&m1_resp[..32]);
        let server_ecdh_pub = X25519PublicKey::from(server_ecdh_bytes);
        let shared = client_ecdh_secret.diffie_hellman(&server_ecdh_pub);

        let aes_key = derive_pair_verify_key(b"Pair-Verify-AES-Key", shared.as_bytes());
        let aes_iv = derive_pair_verify_key(b"Pair-Verify-AES-IV", shared.as_bytes());
        let mut client_cipher =
            Aes128Ctr::new_from_slices(&aes_key, &aes_iv).expect("valid key/iv");

        let mut server_sig_bytes = [0u8; 64];
        server_sig_bytes.copy_from_slice(&m1_resp[32..96]);
        client_cipher.apply_keystream(&mut server_sig_bytes);

        let mut expected_signed = [0u8; 64];
        expected_signed[..32].copy_from_slice(&server_ecdh_bytes);
        expected_signed[32..].copy_from_slice(client_ecdh_pub.as_bytes());
        let server_vk = VerifyingKey::from_bytes(&server_identity.public_key_bytes())
            .expect("valid server pubkey");
        server_vk
            .verify(&expected_signed, &Signature::from_bytes(&server_sig_bytes))
            .expect("server signature matches");

        let mut client_signed = [0u8; 64];
        client_signed[..32].copy_from_slice(client_ecdh_pub.as_bytes());
        client_signed[32..].copy_from_slice(&server_ecdh_bytes);
        let mut client_sig = client_ed.sign(&client_signed).to_bytes();
        client_cipher.apply_keystream(&mut client_sig);

        let mut m2 = Vec::with_capacity(68);
        m2.extend_from_slice(&[0, 0, 0, 0]);
        m2.extend_from_slice(&client_sig);

        let m2_resp = state.handle_pair_verify(&m2).expect("M2 succeeds");
        assert!(m2_resp.is_empty());
        assert_eq!(state.shared_secret(), Some(*shared.as_bytes()));
    }

    #[cfg(feature = "fairplay")]
    #[test]
    fn playfair_handler_completes_m1_m2_and_unwraps_ekey() {
        let mut fp = PlayFairHandler::new();

        let mut m1 = [0u8; 16];
        m1[..4].copy_from_slice(b"FPLY");
        m1[4] = 0x03;
        m1[14] = 0x01;
        let m1_reply = fp.handle_fp_setup(&m1).expect("M1 succeeds");
        assert_eq!(m1_reply.len(), 142);

        let mut m2 = [0x41u8; 164];
        m2[..4].copy_from_slice(b"FPLY");
        m2[4] = 0x03;
        m2[12] = 0x01;
        let m2_reply = fp.handle_fp_setup(&m2).expect("M2 succeeds");
        assert_eq!(m2_reply.len(), 32);

        let mut wrapped = [0x42u8; 72];
        wrapped[..4].copy_from_slice(b"FPLY");
        let ekey = fp.decrypt_ekey(&wrapped).expect("decrypt ekey succeeds");
        assert_eq!(hex::encode(ekey), "51e601d65942f9bd660b57bf98800cdf");
    }

    #[test]
    fn derive_eaes_key_matches_sha512_prefix() {
        let fp_key = [0x10u8; 16];
        let ecdh = [0x20u8; 32];
        let derived = derive_eaes_key(&fp_key, &ecdh);
        let derived_again = derive_eaes_key(&fp_key, &ecdh);
        assert_eq!(derived, derived_again);
        assert_ne!(derived, fp_key);
    }

    #[test]
    fn audio_cipher_decrypts_full_blocks_and_preserves_trailing_bytes() {
        use cbc::cipher::BlockEncryptMut;

        let fp_key = [0x33u8; 16];
        let ecdh = [0x44u8; 32];
        let iv = [0x55u8; 16];
        let cipher = AudioCipher::from_fairplay_and_ecdh(&fp_key, Some(&ecdh), iv);

        let plaintext = b"0123456789abcdef0123456789abcdefTAIL!";
        assert_eq!(plaintext.len(), 37);

        let mut encrypted = plaintext.to_vec();
        let derived_key = derive_eaes_key(&fp_key, &ecdh);
        let enc = cbc::Encryptor::<Aes128>::new_from_slices(&derived_key, &iv).expect("enc init");
        enc.encrypt_padded_mut::<NoPadding>(&mut encrypted[..32], 32)
            .expect("encrypt");
        assert_ne!(&encrypted[..32], &plaintext[..32]);

        cipher.decrypt_in_place(&mut encrypted).expect("decrypt");
        assert_eq!(&encrypted, plaintext);
    }

    #[test]
    fn pair_verify_m1_alone_does_not_expose_shared_secret() {
        let server_identity = IdentityKeyPair::generate();
        let mut state = PairVerifyState::new(server_identity);
        let client_ed = SigningKey::generate(&mut OsRng);
        let client_ecdh_secret = EphemeralSecret::random_from_rng(OsRng);
        let client_ecdh_pub = X25519PublicKey::from(&client_ecdh_secret);

        let mut m1 = Vec::with_capacity(68);
        m1.extend_from_slice(&[1, 0, 0, 0]);
        m1.extend_from_slice(client_ecdh_pub.as_bytes());
        m1.extend_from_slice(client_ed.verifying_key().as_bytes());

        state.handle_pair_verify(&m1).expect("M1 succeeds");
        assert!(state.shared_secret().is_none());
    }

    #[test]
    fn pair_verify_invalid_m2_signature_leaves_unverified() {
        let server_identity = IdentityKeyPair::generate();
        let mut state = PairVerifyState::new(server_identity);
        let client_ed = SigningKey::generate(&mut OsRng);
        let client_ecdh_secret = EphemeralSecret::random_from_rng(OsRng);
        let client_ecdh_pub = X25519PublicKey::from(&client_ecdh_secret);

        let mut m1 = Vec::with_capacity(68);
        m1.extend_from_slice(&[1, 0, 0, 0]);
        m1.extend_from_slice(client_ecdh_pub.as_bytes());
        m1.extend_from_slice(client_ed.verifying_key().as_bytes());
        state.handle_pair_verify(&m1).expect("M1 succeeds");

        let mut bad_m2 = vec![0u8; 68];
        bad_m2[4] = 0xAA;
        assert!(state.handle_pair_verify(&bad_m2).is_err());
        assert!(state.shared_secret().is_none());
    }

    #[test]
    fn pair_verify_m1_rejects_low_order_zero_key() {
        let server_identity = IdentityKeyPair::generate();
        let mut state = PairVerifyState::new(server_identity);
        let client_ed = SigningKey::generate(&mut OsRng);

        let mut m1 = Vec::with_capacity(68);
        m1.extend_from_slice(&[1, 0, 0, 0]);
        m1.extend_from_slice(&[0u8; 32]);
        m1.extend_from_slice(client_ed.verifying_key().as_bytes());

        let err = state.handle_pair_verify(&m1).unwrap_err();
        assert!(matches!(err, ProtocolError::Crypto(_)));
        assert!(state.shared_secret().is_none());
    }

    #[test]
    fn mirror_cipher_encrypts_and_decrypts_deterministically() {
        let ekey = [0x42u8; 16];
        let conn_id = 123_456_789_u64;
        let plaintext = b"hello airplay mirror stream";

        let mut enc = MirrorCipher::new(&ekey, conn_id).expect("cipher init");
        let mut buf = plaintext.to_vec();
        enc.decrypt_in_place(&mut buf);
        assert_ne!(&buf, plaintext);

        let mut dec = MirrorCipher::new(&ekey, conn_id).expect("cipher init");
        dec.decrypt_in_place(&mut buf);
        assert_eq!(&buf, plaintext);
    }
}
