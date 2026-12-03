//! End-to-end authenticated encryption (X25519 + HKDF-SHA256 + ChaCha20-Poly1305).
//!
//! Security model:
//! 1. Both PC and phone share a 6-digit pairing PIN (entered manually, scanned via QR, or
//!    synced over trusted USB). From that PIN we derive a 32-byte PSK via HKDF-SHA256.
//! 2. Each connection generates brand-new ephemeral X25519 keypairs on both sides, providing
//!    forward secrecy even if a PIN is later rotated or leaked.
//! 3. Both peers exchange random 16-byte nonces and prove knowledge of `(shared_secret, PSK)`
//!    using constant-time HMAC-SHA256 verification (`subtle::ConstantTimeEq`).
//! 4. Directional 256-bit ChaCha20-Poly1305 keys are derived for client->server and server->client.
//! 5. Every encrypted frame uses a strictly monotonic 64-bit counter nonce (`direction || counter`)
//!    with the 24-byte wire header passed as AAD, eliminating replay and header-tampering attacks.

use crate::error::{CamSpeakError, Result};
use crate::protocol::{HEADER_SIZE, PacketHeader};
use chacha20poly1305::{
    ChaCha20Poly1305, Key, Nonce,
    aead::{Aead, KeyInit, Payload},
};
use hkdf::Hkdf;
use hmac::{Hmac, Mac};
use rand::{RngCore, rngs::OsRng};
use sha2::Sha256;
use subtle::ConstantTimeEq;
use x25519_dalek::{PublicKey, StaticSecret};

type HmacSha256 = Hmac<Sha256>;

pub const AUTH_TAG_SIZE: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Server,
    Client,
}

/// Ephemeral handshake state holding one side's X25519 secret and random 16-byte nonce.
pub struct HandshakeState {
    secret: StaticSecret,
    public: PublicKey,
    nonce: [u8; 16],
}

impl HandshakeState {
    pub fn new() -> Self {
        let secret = StaticSecret::random_from_rng(OsRng);
        let public = PublicKey::from(&secret);
        let mut nonce = [0u8; 16];
        OsRng.fill_bytes(&mut nonce);
        Self {
            secret,
            public,
            nonce,
        }
    }

    pub fn pubkey_hex(&self) -> String {
        hex::encode(self.public.as_bytes())
    }

    pub fn nonce_hex(&self) -> String {
        hex::encode(self.nonce)
    }

    pub fn nonce_bytes(&self) -> [u8; 16] {
        self.nonce
    }

    /// Derive shared secret, compute/verify mutual HMAC proofs, and construct a `SessionCipher`.
    pub fn finish(
        &self,
        role: Role,
        pin: &str,
        peer_pubkey_hex: &str,
        client_nonce: &[u8; 16],
        server_nonce: &[u8; 16],
    ) -> Result<(SessionCipher, [u8; 32], [u8; 32])> {
        let peer_bytes = hex::decode(peer_pubkey_hex).map_err(|e| {
            CamSpeakError::auth_rejected(&format!("invalid peer public key hex: {e}"))
        })?;
        if peer_bytes.len() != 32 {
            return Err(CamSpeakError::auth_rejected(
                "peer X25519 public key must be 32 bytes",
            ));
        }
        let mut peer_arr = [0u8; 32];
        peer_arr.copy_from_slice(&peer_bytes);
        let peer_pub = PublicKey::from(peer_arr);

        let shared = self.secret.diffie_hellman(&peer_pub);
        let psk = derive_psk(pin);

        // Compute deterministic mutual authentication tags bound to both ephemeral keys and nonces.
        let server_mac = compute_auth_mac(&psk, shared.as_bytes(), client_nonce, server_nonce, b"camspeak-server-auth");
        let client_mac = compute_auth_mac(&psk, shared.as_bytes(), client_nonce, server_nonce, b"camspeak-client-auth");

        // Derive independent directional ChaCha20-Poly1305 session keys.
        let mut salt = [0u8; 32];
        salt[0..16].copy_from_slice(client_nonce);
        salt[16..32].copy_from_slice(server_nonce);

        let mut ikm = [0u8; 64];
        ikm[0..32].copy_from_slice(shared.as_bytes());
        ikm[32..64].copy_from_slice(&psk);

        let hk = Hkdf::<Sha256>::new(Some(&salt), &ikm);
        let mut c2s_key = [0u8; 32];
        let mut s2c_key = [0u8; 32];
        hk.expand(b"camspeak-v1-c2s", &mut c2s_key)
            .map_err(|_| CamSpeakError::auth_rejected("HKDF expand failed for c2s key"))?;
        hk.expand(b"camspeak-v1-s2c", &mut s2c_key)
            .map_err(|_| CamSpeakError::auth_rejected("HKDF expand failed for s2c key"))?;

        let (tx_key, rx_key, tx_dir, rx_dir) = match role {
            Role::Client => (c2s_key, s2c_key, 0x01u32, 0x02u32),
            Role::Server => (s2c_key, c2s_key, 0x02u32, 0x01u32),
        };

        let cipher = SessionCipher {
            tx: ChaCha20Poly1305::new(Key::from_slice(&tx_key)),
            rx: ChaCha20Poly1305::new(Key::from_slice(&rx_key)),
            tx_dir,
            rx_dir,
            tx_counter: 0,
            rx_expected_min: 0,
        };

        Ok((cipher, server_mac, client_mac))
    }
}

impl Default for HandshakeState {
    fn default() -> Self {
        Self::new()
    }
}

pub fn decode_nonce_hex(s: &str) -> Result<[u8; 16]> {
    let raw = hex::decode(s)
        .map_err(|e| CamSpeakError::auth_rejected(&format!("invalid nonce hex: {e}")))?;
    if raw.len() != 16 {
        return Err(CamSpeakError::auth_rejected("handshake nonce must be 16 bytes"));
    }
    let mut out = [0u8; 16];
    out.copy_from_slice(&raw);
    Ok(out)
}

pub fn verify_mac_hex(expected: &[u8; 32], provided_hex: &str) -> Result<()> {
    let raw = hex::decode(provided_hex)
        .map_err(|e| CamSpeakError::auth_rejected(&format!("invalid auth MAC hex: {e}")))?;
    if raw.len() != 32 {
        return Err(CamSpeakError::auth_rejected("auth MAC must be 32 bytes"));
    }
    if expected.ct_eq(&raw).unwrap_u8() == 1 {
        Ok(())
    } else {
        Err(CamSpeakError::auth_rejected(
            "PIN mismatch between phone and PC",
        ))
    }
}

pub fn generate_pairing_pin() -> String {
    let mut bytes = [0u8; 4];
    OsRng.fill_bytes(&mut bytes);
    let val = u32::from_le_bytes(bytes) % 1_000_000;
    format!("{val:06}")
}

pub fn generate_session_id() -> String {
    let mut bytes = [0u8; 8];
    OsRng.fill_bytes(&mut bytes);
    hex::encode(bytes)
}

fn derive_psk(pin: &str) -> [u8; 32] {
    let hk = Hkdf::<Sha256>::new(Some(b"CamSpeak-v1-Pairing-Salt"), pin.trim().as_bytes());
    let mut psk = [0u8; 32];
    let _ = hk.expand(b"camspeak-psk", &mut psk);
    psk
}

fn compute_auth_mac(
    psk: &[u8; 32],
    shared_secret: &[u8; 32],
    client_nonce: &[u8; 16],
    server_nonce: &[u8; 16],
    domain: &[u8],
) -> [u8; 32] {
    let mut mac = <HmacSha256 as Mac>::new_from_slice(psk).expect("HMAC accepts 32-byte key");
    mac.update(domain);
    mac.update(shared_secret);
    mac.update(client_nonce);
    mac.update(server_nonce);
    let res = mac.finalize().into_bytes();
    let mut out = [0u8; 32];
    out.copy_from_slice(&res);
    out
}

/// Stateful directional AEAD cipher with strict monotonic sequence anti-replay.
pub struct SessionCipher {
    tx: ChaCha20Poly1305,
    rx: ChaCha20Poly1305,
    tx_dir: u32,
    rx_dir: u32,
    tx_counter: u64,
    rx_expected_min: u64,
}

impl SessionCipher {
    fn make_nonce(dir: u32, counter: u64) -> [u8; 12] {
        let mut n = [0u8; 12];
        n[0..4].copy_from_slice(&dir.to_le_bytes());
        n[4..12].copy_from_slice(&counter.to_le_bytes());
        n
    }

    /// Encrypts `plaintext` and updates `header.seq` + `header.payload_len` + `FLAG_ENCRYPTED`.
    /// Returns the encoded 24-byte header and the ciphertext bytes ready to write to the socket.
    pub fn encrypt_packet(
        &mut self,
        header: &mut PacketHeader,
        plaintext: &[u8],
    ) -> Result<([u8; HEADER_SIZE], Vec<u8>)> {
        let seq = self.tx_counter;
        self.tx_counter = self.tx_counter.checked_add(1).ok_or_else(|| {
            CamSpeakError::decrypt_failed(header.seq, "session nonce counter exhausted")
        })?;

        header.seq = seq as u32;
        header.flags |= crate::protocol::FLAG_ENCRYPTED;
        header.payload_len = (plaintext.len() + AUTH_TAG_SIZE) as u32;
        let aad = header.encode();

        let nonce_bytes = Self::make_nonce(self.tx_dir, seq);
        let ciphertext = self
            .tx
            .encrypt(
                Nonce::from_slice(&nonce_bytes),
                Payload {
                    msg: plaintext,
                    aad: &aad,
                },
            )
            .map_err(|_| CamSpeakError::decrypt_failed(header.seq, "AEAD encryption failure"))?;

        Ok((aad, ciphertext))
    }

    /// Verifies monotonic sequence ordering and decrypts `ciphertext` using the exact raw wire header as AAD.
    pub fn decrypt_packet(
        &mut self,
        header: &PacketHeader,
        raw_header: &[u8; HEADER_SIZE],
        ciphertext: &[u8],
    ) -> Result<Vec<u8>> {
        if !header.is_encrypted() {
            return Err(CamSpeakError::decrypt_failed(
                header.seq,
                "unencrypted packet received after handshake completed",
            ));
        }
        let seq = header.seq as u64;
        if seq < self.rx_expected_min {
            return Err(CamSpeakError::replay_detected(header.seq));
        }

        let nonce_bytes = Self::make_nonce(self.rx_dir, seq);
        let plaintext = self
            .rx
            .decrypt(
                Nonce::from_slice(&nonce_bytes),
                Payload {
                    msg: ciphertext,
                    aad: raw_header,
                },
            )
            .map_err(|_| {
                CamSpeakError::decrypt_failed(header.seq, "authentication tag mismatch")
            })?;

        self.rx_expected_min = seq + 1;
        Ok(plaintext)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{MessageType, PROTOCOL_VERSION};

    #[test]
    fn handshake_and_aead_roundtrip_and_tamper_rejection() {
        let pin = "482910";
        let client_hs = HandshakeState::new();
        let server_hs = HandshakeState::new();

        let c_nonce = client_hs.nonce_bytes();
        let s_nonce = server_hs.nonce_bytes();

        let (mut server_cipher, s_mac, c_mac_expected) = server_hs
            .finish(Role::Server, pin, &client_hs.pubkey_hex(), &c_nonce, &s_nonce)
            .unwrap();
        let (mut client_cipher, s_mac_expected, c_mac) = client_hs
            .finish(Role::Client, pin, &server_hs.pubkey_hex(), &c_nonce, &s_nonce)
            .unwrap();

        verify_mac_hex(&s_mac_expected, &hex::encode(s_mac)).unwrap();
        verify_mac_hex(&c_mac_expected, &hex::encode(c_mac)).unwrap();

        // Wrong PIN must fail verification
        let (_, wrong_s_mac, _) = server_hs
            .finish(Role::Server, "000000", &client_hs.pubkey_hex(), &c_nonce, &s_nonce)
            .unwrap();
        assert!(verify_mac_hex(&s_mac_expected, &hex::encode(wrong_s_mac)).is_err());

        // Encrypt client -> server
        let mut hdr = PacketHeader {
            version: PROTOCOL_VERSION,
            msg_type: MessageType::AudioFrame,
            flags: 0,
            seq: 0,
            pts_us: 999,
            payload_len: 0,
        };
        let (raw_hdr, ct) = client_cipher.encrypt_packet(&mut hdr, b"hello-camspeak").unwrap();
        let decoded_hdr = PacketHeader::decode(&raw_hdr).unwrap();
        let pt = server_cipher
            .decrypt_packet(&decoded_hdr, &raw_hdr, &ct)
            .unwrap();
        assert_eq!(pt, b"hello-camspeak");

        // Replay of packet #0 must be blocked
        let replay = server_cipher.decrypt_packet(&decoded_hdr, &raw_hdr, &ct);
        assert_eq!(replay.unwrap_err().code, "CS-SEC-203");

        // Header tampering (mutating pts_us) must fail AEAD tag check
        let mut hdr2 = PacketHeader {
            version: PROTOCOL_VERSION,
            msg_type: MessageType::AudioFrame,
            flags: 0,
            seq: 0,
            pts_us: 1000,
            payload_len: 0,
        };
        let (mut raw_hdr2, ct2) = client_cipher.encrypt_packet(&mut hdr2, b"frame2").unwrap();
        raw_hdr2[12] ^= 0xFF;
        let decoded_hdr2 = PacketHeader::decode(&raw_hdr2).unwrap();
        let tampered = server_cipher.decrypt_packet(&decoded_hdr2, &raw_hdr2, &ct2);
        assert_eq!(tampered.unwrap_err().code, "CS-SEC-202");
    }
}
