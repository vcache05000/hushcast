use aes_gcm::aead::{Aead, AeadInPlace, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use anyhow::{anyhow, Result};
use rand::rngs::OsRng;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use std::time::Instant;
use zeroize::{Zeroize, ZeroizeOnDrop};

/// Wire message types.
pub const MSG_AUDIO: u8 = 0x01;
pub const MSG_REKEY: u8 = 0x02;
pub const MSG_HEARTBEAT: u8 = 0x03;
pub const MSG_CLIENT_STATS: u8 = 0x04;
pub const MSG_CLIENT_MODE: u8 = 0x05;

/// Fixed codec identifiers in byte 13 of the authenticated header.
pub const CODEC_PCM16: u8 = 0x01;
pub const CODEC_OPUS: u8 = 0x02;

/// Header length: [msg_type: 1B][stream_id: 4B BE][counter: 8B BE][codec_id: 1B].
pub const HEADER_LEN: usize = 14;
/// AES-256-GCM authentication tag size.
pub const TAG_LEN: usize = 16;

/// Client-to-server encrypted 10s stats report payload (no keys/secrets).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClientStatsReport {
    pub underruns: u32,
    pub p95_gap_ms: f32,
    pub max_gap_ms: f32,
    pub buffer_ms: u16,
}

/// Client-to-server authenticated buffer mode update payload.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClientModeUpdate {
    pub mode: String,
}

/// Session-level AES-256-GCM encryption state with monotonic counter and zeroization.
#[derive(Zeroize, ZeroizeOnDrop)]
pub struct SessionCrypto {
    key: [u8; 32],
    /// Cached AES-256-GCM instance so the per-frame hot path never redoes the
    /// AES key schedule. Rebuilt only on `from_key`/`rotate`.
    #[zeroize(skip)]
    cipher: Aes256Gcm,
    nonce_prefix: [u8; 4],
    stream_id: u32,
    counter: u64,
    #[zeroize(skip)]
    encrypt_count: u64,
    #[zeroize(skip)]
    encrypt_total_ns: u128,
    #[zeroize(skip)]
    encrypt_max_ns: u128,
}

impl SessionCrypto {
    fn make_cipher(key: &[u8; 32]) -> Aes256Gcm {
        // Key length is fixed by the type, so this cannot fail.
        Aes256Gcm::new_from_slice(key).expect("AES-256 key must be 32 bytes")
    }

    pub fn from_key(key: [u8; 32]) -> Self {
        let mut nonce_prefix = [0u8; 4];
        let mut sid_bytes = [0u8; 4];
        OsRng.fill_bytes(&mut nonce_prefix);
        OsRng.fill_bytes(&mut sid_bytes);
        Self {
            key,
            cipher: Self::make_cipher(&key),
            nonce_prefix,
            stream_id: u32::from_be_bytes(sid_bytes),
            counter: 1,
            encrypt_count: 0,
            encrypt_total_ns: 0,
            encrypt_max_ns: 0,
        }
    }

    pub fn nonce_prefix(&self) -> [u8; 4] {
        self.nonce_prefix
    }

    /// Distinct 4-byte nonce prefix for client->server encrypted stats so nonces never collide.
    pub fn client_stats_prefix(server_prefix: &[u8; 4]) -> [u8; 4] {
        [
            !server_prefix[0],
            !server_prefix[1],
            !server_prefix[2],
            !server_prefix[3],
        ]
    }

    pub fn stream_id(&self) -> u32 {
        self.stream_id
    }

    pub fn current_counter(&self) -> u64 {
        self.counter
    }

    /// Build the 12-byte AES-GCM nonce: `[4B prefix || 8B counter BE]`.
    pub fn build_nonce(prefix: &[u8; 4], counter: u64) -> [u8; 12] {
        let mut nonce = [0u8; 12];
        nonce[..4].copy_from_slice(prefix);
        nonce[4..].copy_from_slice(&counter.to_be_bytes());
        nonce
    }

    /// Build the 14-byte authenticated header used as AAD.
    pub fn build_header(
        msg_type: u8,
        stream_id: u32,
        counter: u64,
        codec_id: u8,
    ) -> [u8; HEADER_LEN] {
        let mut hdr = [0u8; HEADER_LEN];
        hdr[0] = msg_type;
        hdr[1..5].copy_from_slice(&stream_id.to_be_bytes());
        hdr[5..13].copy_from_slice(&counter.to_be_bytes());
        hdr[13] = codec_id;
        hdr
    }

    /// Encrypt an audio frame (with 8-byte capture_ts_us prefix in payload) and advance counter.
    pub fn encrypt_audio_frame(&mut self, codec_id: u8, plaintext: &[u8]) -> Result<Vec<u8>> {
        self.encrypt_with_type(MSG_AUDIO, codec_id, plaintext)
    }

    /// Fast path for the 20 ms audio loop: writes `[header][ts][ciphertext][tag]`
    /// into a reusable buffer so no intermediate timestamp/ciphertext allocation is needed.
    pub fn encrypt_audio_frame_into(
        &mut self,
        codec_id: u8,
        capture_ts_us: u64,
        plaintext: &[u8],
        out: &mut Vec<u8>,
    ) -> Result<()> {
        let counter = self.next_counter()?;
        let header = Self::build_header(MSG_AUDIO, self.stream_id, counter, codec_id);
        let nonce_bytes = Self::build_nonce(&self.nonce_prefix, counter);

        out.clear();
        out.reserve(HEADER_LEN + 8 + plaintext.len() + TAG_LEN);
        out.extend_from_slice(&header);
        out.extend_from_slice(&capture_ts_us.to_be_bytes());
        out.extend_from_slice(plaintext);
        self.seal(&nonce_bytes, &header, out)
    }

    fn next_counter(&mut self) -> Result<u64> {
        let counter = self.counter;
        self.counter = self
            .counter
            .checked_add(1)
            .ok_or_else(|| anyhow!("frame counter overflow"))?;
        Ok(counter)
    }

    /// Encrypt `out[HEADER_LEN..]` in place and append the authentication tag.
    fn seal(
        &mut self,
        nonce: &[u8; 12],
        header: &[u8; HEADER_LEN],
        out: &mut Vec<u8>,
    ) -> Result<()> {
        let start = Instant::now();
        let tag = self
            .cipher
            .encrypt_in_place_detached(Nonce::from_slice(nonce), header, &mut out[HEADER_LEN..])
            .map_err(|_| anyhow!("AES-256-GCM encryption failed"))?;
        out.extend_from_slice(&tag);

        let elapsed_ns = start.elapsed().as_nanos();
        self.encrypt_count += 1;
        self.encrypt_total_ns += elapsed_ns;
        if elapsed_ns > self.encrypt_max_ns {
            self.encrypt_max_ns = elapsed_ns;
        }
        Ok(())
    }

    fn encrypt_with_type(
        &mut self,
        msg_type: u8,
        codec_id: u8,
        plaintext: &[u8],
    ) -> Result<Vec<u8>> {
        let counter = self.next_counter()?;
        let header = Self::build_header(msg_type, self.stream_id, counter, codec_id);
        let nonce_bytes = Self::build_nonce(&self.nonce_prefix, counter);

        let mut out = Vec::with_capacity(HEADER_LEN + plaintext.len() + TAG_LEN);
        out.extend_from_slice(&header);
        out.extend_from_slice(plaintext);
        self.seal(&nonce_bytes, &header, &mut out)?;
        Ok(out)
    }

    /// Encrypt an authenticated heartbeat (`kind = 0`) or resync (`kind = 1`) control frame.
    pub fn encrypt_heartbeat_frame(&mut self, kind: u8) -> Result<Vec<u8>> {
        self.encrypt_with_type(MSG_HEARTBEAT, 0x00, &[kind])
    }

    /// Encrypt an authenticated heartbeat (`kind = 0`) carrying smoothed RTT in ms.
    pub fn encrypt_heartbeat_with_rtt(&mut self, rtt_ms: u16) -> Result<Vec<u8>> {
        let mut payload = [0u8; 3];
        payload[0] = 0;
        payload[1..3].copy_from_slice(&rtt_ms.to_be_bytes());
        self.encrypt_with_type(MSG_HEARTBEAT, 0x00, &payload)
    }

    /// Encrypt a rekey control message carrying `(new_key || new_prefix || new_stream_id)`.
    pub fn encrypt_rekey_frame(
        &mut self,
        new_key: &[u8; 32],
        new_prefix: &[u8; 4],
        new_stream_id: u32,
    ) -> Result<Vec<u8>> {
        let mut payload = [0u8; 40];
        payload[..32].copy_from_slice(new_key);
        payload[32..36].copy_from_slice(new_prefix);
        payload[36..40].copy_from_slice(&new_stream_id.to_be_bytes());
        let res = self.encrypt_with_type(MSG_REKEY, 0x00, &payload);
        payload.zeroize();
        res
    }

    pub fn take_bench_stats(&mut self) -> Option<(f64, f64, u64)> {
        if self.encrypt_count == 0 {
            return None;
        }
        let avg_us = (self.encrypt_total_ns as f64 / self.encrypt_count as f64) / 1000.0;
        let max_us = self.encrypt_max_ns as f64 / 1000.0;
        let count = self.encrypt_count;
        self.encrypt_count = 0;
        self.encrypt_total_ns = 0;
        self.encrypt_max_ns = 0;
        Some((avg_us, max_us, count))
    }

    pub fn rotate(&mut self, new_key: [u8; 32], new_prefix: [u8; 4], new_stream_id: u32) {
        self.cipher = Self::make_cipher(&new_key);
        self.key.zeroize();
        self.key = new_key;
        self.nonce_prefix = new_prefix;
        self.stream_id = new_stream_id;
        self.counter = 1;
    }
}

/// Decrypted frame components.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecryptedFrame {
    pub msg_type: u8,
    pub stream_id: u32,
    pub counter: u64,
    pub codec_id: u8,
    pub payload: Vec<u8>,
}

/// Decrypt and verify an encrypted wire packet, enforcing `last_counter` replay protection.
pub fn decrypt_and_verify(
    key: &[u8; 32],
    nonce_prefix: &[u8; 4],
    last_counter: &mut u64,
    packet: &[u8],
) -> Result<DecryptedFrame> {
    if packet.len() < HEADER_LEN + TAG_LEN {
        return Err(anyhow!("packet too short"));
    }
    let header = &packet[..HEADER_LEN];
    let msg_type = header[0];
    let stream_id = u32::from_be_bytes([header[1], header[2], header[3], header[4]]);
    let counter = u64::from_be_bytes([
        header[5], header[6], header[7], header[8], header[9], header[10], header[11], header[12],
    ]);
    let codec_id = header[13];

    if counter <= *last_counter {
        return Err(anyhow!("replayed or out-of-order frame counter {counter}"));
    }

    let nonce_bytes = SessionCrypto::build_nonce(nonce_prefix, counter);
    let cipher = Aes256Gcm::new_from_slice(key)
        .map_err(|_| anyhow!("invalid AES-256 key length"))?;

    let payload = cipher
        .decrypt(
            Nonce::from_slice(&nonce_bytes),
            Payload {
                msg: &packet[HEADER_LEN..],
                aad: header,
            },
        )
        .map_err(|_| anyhow!("AES-256-GCM authentication failed"))?;

    *last_counter = counter;
    Ok(DecryptedFrame {
        msg_type,
        stream_id,
        counter,
        codec_id,
        payload,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audio_frame_into_reuses_buffer_and_prefixes_timestamp() {
        let key = [0x33u8; 32];
        let mut sc = SessionCrypto::from_key(key);
        let prefix = sc.nonce_prefix();
        let mut out = Vec::new();

        sc.encrypt_audio_frame_into(CODEC_OPUS, 123_456, b"opus-payload", &mut out)
            .unwrap();
        let capacity = out.capacity();
        assert_eq!(out.len(), HEADER_LEN + 8 + b"opus-payload".len() + TAG_LEN);

        let mut last = 0u64;
        let dec = decrypt_and_verify(&key, &prefix, &mut last, &out).unwrap();
        assert_eq!(dec.codec_id, CODEC_OPUS);
        assert_eq!(&dec.payload[..8], &123_456u64.to_be_bytes());
        assert_eq!(&dec.payload[8..], b"opus-payload");

        // Reusing the same buffer must not shrink it or corrupt the next packet.
        sc.encrypt_audio_frame_into(CODEC_PCM16, 999, b"second", &mut out)
            .unwrap();
        assert!(out.capacity() >= capacity);
        let dec2 = decrypt_and_verify(&key, &prefix, &mut last, &out).unwrap();
        assert_eq!(dec2.codec_id, CODEC_PCM16);
        assert_eq!(&dec2.payload[8..], b"second");
        assert_eq!(dec2.counter, dec.counter + 1);
    }

    #[test]
    fn nonce_uniqueness_and_construction() {
        let prefix = [0xAA, 0xBB, 0xCC, 0xDD];
        let n1 = SessionCrypto::build_nonce(&prefix, 1);
        let n2 = SessionCrypto::build_nonce(&prefix, 2);
        assert_ne!(n1, n2);
        assert_eq!(&n1[..4], &prefix);
        assert_eq!(&n1[4..], &1u64.to_be_bytes());
    }

    #[test]
    fn encrypt_decrypt_roundtrip_and_replay_rejection() {
        let key = [0x42u8; 32];
        let mut sc = SessionCrypto::from_key(key);
        let prefix = sc.nonce_prefix();

        let p1 = sc.encrypt_audio_frame(CODEC_OPUS, b"hello-audio-1").unwrap();
        let p2 = sc.encrypt_audio_frame(CODEC_OPUS, b"hello-audio-2").unwrap();
        let p3 = sc.encrypt_audio_frame(CODEC_OPUS, b"hello-audio-3").unwrap();

        let mut last = 0u64;
        let d1 = decrypt_and_verify(&key, &prefix, &mut last, &p1).unwrap();
        assert_eq!(d1.payload, b"hello-audio-1");
        assert_eq!(d1.counter, 1);

        let d3 = decrypt_and_verify(&key, &prefix, &mut last, &p3).unwrap();
        assert_eq!(d3.counter, 3);

        assert!(decrypt_and_verify(&key, &prefix, &mut last, &p1).is_err());
        assert!(decrypt_and_verify(&key, &prefix, &mut last, &p2).is_err());
        assert!(decrypt_and_verify(&key, &prefix, &mut last, &p3).is_err());
    }

    #[test]
    fn tamper_detection_ciphertext_and_header() {
        let key = [0x11u8; 32];
        let mut sc = SessionCrypto::from_key(key);
        let prefix = sc.nonce_prefix();
        let pkt = sc.encrypt_audio_frame(CODEC_PCM16, b"sensitive-pcm-frame").unwrap();

        let mut bad_ct = pkt.clone();
        bad_ct[HEADER_LEN + 2] ^= 0x01;
        let mut last = 0u64;
        assert!(decrypt_and_verify(&key, &prefix, &mut last, &bad_ct).is_err());

        let mut bad_hdr = pkt.clone();
        bad_hdr[13] ^= 0x02;
        assert!(decrypt_and_verify(&key, &prefix, &mut last, &bad_hdr).is_err());

        let wrong_key = [0x99u8; 32];
        assert!(decrypt_and_verify(&wrong_key, &prefix, &mut last, &pkt).is_err());
    }

    #[test]
    fn key_rotation_roundtrip() {
        let key1 = [0x01u8; 32];
        let mut sc = SessionCrypto::from_key(key1);
        let prefix1 = sc.nonce_prefix();

        let new_key = [0x02u8; 32];
        let new_prefix = [0x10, 0x20, 0x30, 0x40];
        let new_sid = 0xDEAD_BEEF;

        let rekey_pkt = sc.encrypt_rekey_frame(&new_key, &new_prefix, new_sid).unwrap();
        let mut last = 0u64;
        let dec = decrypt_and_verify(&key1, &prefix1, &mut last, &rekey_pkt).unwrap();
        assert_eq!(dec.msg_type, MSG_REKEY);
        assert_eq!(dec.payload.len(), 40);

        sc.rotate(new_key, new_prefix, new_sid);
        let frame2 = sc.encrypt_audio_frame(CODEC_OPUS, b"after-rekey").unwrap();
        let mut last2 = 0u64;
        let dec2 = decrypt_and_verify(&new_key, &new_prefix, &mut last2, &frame2).unwrap();
        assert_eq!(dec2.payload, b"after-rekey");
        assert_eq!(dec2.stream_id, new_sid);
    }
}
