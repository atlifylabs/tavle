use chacha20poly1305::{
    KeyInit, XChaCha20Poly1305, XNonce,
    aead::{Aead, Payload},
};
use hkdf::Hkdf;
use rand::{RngCore, rngs::OsRng};
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use zeroize::{Zeroize, ZeroizeOnDrop};

use crate::keys::{IdentityError, IdentityKeypair, ed25519_pubkey_hex_to_x25519};

#[derive(Clone, Zeroize, ZeroizeOnDrop)]
pub struct BoardKeyEpoch {
    pub epoch: u32,
    pub secret: [u8; 32],
}

impl BoardKeyEpoch {
    pub fn generate(epoch: u32) -> Self {
        let mut secret = [0u8; 32];
        OsRng.fill_bytes(&mut secret);
        Self { epoch, secret }
    }

    pub fn from_hex(epoch: u32, hex_str: &str) -> Result<Self, IdentityError> {
        let raw = hex::decode(hex_str.trim())
            .map_err(|e| IdentityError::Crypto(format!("bad board key hex: {e}")))?;
        let secret: [u8; 32] = raw
            .try_into()
            .map_err(|_| IdentityError::Crypto("expected 32-byte board secret".into()))?;
        Ok(Self { epoch, secret })
    }

    pub fn secret_hex(&self) -> String {
        hex::encode(self.secret)
    }
}

pub fn derive_payload_key(secret: &[u8; 32], board_id: &str, epoch: u32) -> [u8; 32] {
    let hk = Hkdf::<Sha256>::new(Some(board_id.as_bytes()), secret);
    let mut info = Vec::with_capacity(32);
    info.extend_from_slice(b"atlify-board:payload:v1:");
    info.extend_from_slice(&epoch.to_be_bytes());
    let mut okm = [0u8; 32];
    hk.expand(&info, &mut okm)
        .expect("32-byte HKDF expansion never fails");
    okm
}

pub fn encrypt_event(
    secret: &[u8; 32],
    board_id: &str,
    epoch: u32,
    aad: &[u8],
    plaintext: &[u8],
) -> Result<([u8; 24], Vec<u8>), IdentityError> {
    let mut key = derive_payload_key(secret, board_id, epoch);
    let cipher = XChaCha20Poly1305::new((&key).into());
    key.zeroize();
    let mut nonce_bytes = [0u8; 24];
    OsRng.fill_bytes(&mut nonce_bytes);
    let nonce = XNonce::from_slice(&nonce_bytes);
    let ct = cipher
        .encrypt(
            nonce,
            Payload {
                msg: plaintext,
                aad,
            },
        )
        .map_err(|e| IdentityError::Crypto(format!("event encryption failed: {e}")))?;
    Ok((nonce_bytes, ct))
}

pub fn decrypt_event(
    secret: &[u8; 32],
    board_id: &str,
    epoch: u32,
    aad: &[u8],
    nonce_bytes: &[u8; 24],
    ciphertext: &[u8],
) -> Result<Vec<u8>, IdentityError> {
    let mut key = derive_payload_key(secret, board_id, epoch);
    let cipher = XChaCha20Poly1305::new((&key).into());
    key.zeroize();
    let nonce = XNonce::from_slice(nonce_bytes);
    cipher
        .decrypt(
            nonce,
            Payload {
                msg: ciphertext,
                aad,
            },
        )
        .map_err(|_| {
            IdentityError::Crypto(
                "event decryption failed (wrong board key or tampered ciphertext)".into(),
            )
        })
}

pub type EncryptedBlob = ([u8; 32], [u8; 24], Vec<u8>);

pub fn encrypt_blob(plaintext: &[u8]) -> Result<EncryptedBlob, IdentityError> {
    let mut key = [0u8; 32];
    let mut nonce_bytes = [0u8; 24];
    OsRng.fill_bytes(&mut key);
    OsRng.fill_bytes(&mut nonce_bytes);
    let cipher = XChaCha20Poly1305::new((&key).into());
    let ct = cipher
        .encrypt(XNonce::from_slice(&nonce_bytes), plaintext)
        .map_err(|e| IdentityError::Crypto(format!("blob encryption failed: {e}")))?;
    Ok((key, nonce_bytes, ct))
}

pub fn decrypt_blob(
    key: &[u8; 32],
    nonce_bytes: &[u8; 24],
    ciphertext: &[u8],
) -> Result<Vec<u8>, IdentityError> {
    let cipher = XChaCha20Poly1305::new(key.into());
    cipher
        .decrypt(XNonce::from_slice(nonce_bytes), ciphertext)
        .map_err(|_| IdentityError::Crypto("blob decryption failed".into()))
}

/// Encrypted board epoch key wrapped for a specific member's Ed25519 identity (via X25519 ECDH).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SealedBoardKey {
    pub recipient_pubkey: String,
    pub ephemeral_x25519_pubkey: String,
    pub nonce: String,
    pub ciphertext: String,
}

pub fn seal_key_for_recipient(
    recipient_ed25519_pubkey_hex: &str,
    board_secret: &[u8; 32],
    board_id: &str,
    epoch: u32,
) -> Result<SealedBoardKey, IdentityError> {
    let recipient_x25519 = ed25519_pubkey_hex_to_x25519(recipient_ed25519_pubkey_hex)?;
    let eph_secret = x25519_dalek::StaticSecret::random_from_rng(OsRng);
    let eph_public = x25519_dalek::PublicKey::from(&eph_secret);
    let shared = eph_secret.diffie_hellman(&recipient_x25519);

    let hk = Hkdf::<Sha256>::new(Some(board_id.as_bytes()), shared.as_bytes());
    let mut info = Vec::new();
    info.extend_from_slice(b"atlify-board:seal-key:v1:");
    info.extend_from_slice(&epoch.to_be_bytes());
    info.extend_from_slice(eph_public.as_bytes());
    info.extend_from_slice(recipient_x25519.as_bytes());
    let mut wrap_key = [0u8; 32];
    hk.expand(&info, &mut wrap_key)
        .expect("32-byte HKDF expansion");

    let cipher = XChaCha20Poly1305::new((&wrap_key).into());
    wrap_key.zeroize();
    let mut nonce_bytes = [0u8; 24];
    OsRng.fill_bytes(&mut nonce_bytes);
    let ct = cipher
        .encrypt(
            XNonce::from_slice(&nonce_bytes),
            Payload {
                msg: board_secret,
                aad: board_id.as_bytes(),
            },
        )
        .map_err(|e| IdentityError::Crypto(format!("key seal failed: {e}")))?;

    Ok(SealedBoardKey {
        recipient_pubkey: recipient_ed25519_pubkey_hex.to_ascii_lowercase(),
        ephemeral_x25519_pubkey: hex::encode(eph_public.as_bytes()),
        nonce: hex::encode(nonce_bytes),
        ciphertext: hex::encode(ct),
    })
}

pub fn open_sealed_key(
    our_identity: &IdentityKeypair,
    sealed: &SealedBoardKey,
    board_id: &str,
    epoch: u32,
) -> Result<[u8; 32], IdentityError> {
    let eph_raw = hex::decode(&sealed.ephemeral_x25519_pubkey)
        .map_err(|e| IdentityError::Crypto(format!("bad ephemeral key hex: {e}")))?;
    let eph_arr: [u8; 32] = eph_raw
        .try_into()
        .map_err(|_| IdentityError::Crypto("expected 32-byte ephemeral x25519 key".into()))?;
    let eph_public = x25519_dalek::PublicKey::from(eph_arr);

    let our_x25519_secret = our_identity.to_x25519_secret();
    let our_x25519_public = x25519_dalek::PublicKey::from(&our_x25519_secret);
    let shared = our_x25519_secret.diffie_hellman(&eph_public);

    let hk = Hkdf::<Sha256>::new(Some(board_id.as_bytes()), shared.as_bytes());
    let mut info = Vec::new();
    info.extend_from_slice(b"atlify-board:seal-key:v1:");
    info.extend_from_slice(&epoch.to_be_bytes());
    info.extend_from_slice(eph_public.as_bytes());
    info.extend_from_slice(our_x25519_public.as_bytes());
    let mut wrap_key = [0u8; 32];
    hk.expand(&info, &mut wrap_key)
        .expect("32-byte HKDF expansion");

    let nonce_raw = hex::decode(&sealed.nonce)
        .map_err(|e| IdentityError::Crypto(format!("bad nonce hex: {e}")))?;
    let nonce_arr: [u8; 24] = nonce_raw
        .try_into()
        .map_err(|_| IdentityError::Crypto("expected 24-byte nonce".into()))?;
    let ct = hex::decode(&sealed.ciphertext)
        .map_err(|e| IdentityError::Crypto(format!("bad ciphertext hex: {e}")))?;

    let cipher = XChaCha20Poly1305::new((&wrap_key).into());
    wrap_key.zeroize();
    let pt = cipher
        .decrypt(
            XNonce::from_slice(&nonce_arr),
            Payload {
                msg: &ct,
                aad: board_id.as_bytes(),
            },
        )
        .map_err(|_| IdentityError::Crypto("failed to unseal board key".into()))?;
    let secret: [u8; 32] = pt
        .try_into()
        .map_err(|_| IdentityError::Crypto("unsealed key wrong length".into()))?;
    Ok(secret)
}
