use curve25519_dalek::edwards::CompressedEdwardsY;
use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use rand::rngs::OsRng;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha512};
use thiserror::Error;
use zeroize::Zeroize;

pub const DOMAIN_EVENT: &[u8] = b"atlify-board:event:v1\0";
pub const DOMAIN_DELEGATION: &[u8] = b"atlify-board:delegation:v1\0";
pub const DOMAIN_INVITE: &[u8] = b"atlify-board:invite:v1\0";
pub const DOMAIN_ROTATION: &[u8] = b"atlify-board:rotation:v1\0";
pub const DOMAIN_SYNC_AUTH: &[u8] = b"atlify-board:sync-auth:v1\0";
pub const DOMAIN_QUORUM: &[u8] = b"atlify-board:quorum:v1\0";

#[derive(Debug, Error)]
pub enum IdentityError {
    #[error("invalid public key: {0}")]
    InvalidPublicKey(String),
    #[error("invalid secret key: {0}")]
    InvalidSecretKey(String),
    #[error("invalid signature: {0}")]
    InvalidSignature(String),
    #[error("cryptographic operation failed: {0}")]
    Crypto(String),
    #[error("delegation invalid or expired: {0}")]
    InvalidDelegation(String),
    #[error("invite ticket invalid or expired: {0}")]
    InvalidTicket(String),
    #[error("storage I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("serialization error: {0}")]
    Serde(String),
}

#[derive(Clone)]
pub struct IdentityKeypair {
    signing: SigningKey,
}

impl std::fmt::Debug for IdentityKeypair {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IdentityKeypair")
            .field("public_key", &self.public_key_hex())
            .finish()
    }
}

impl IdentityKeypair {
    pub fn generate() -> Self {
        let mut rng = OsRng;
        let signing = SigningKey::generate(&mut rng);
        Self { signing }
    }

    pub fn from_bytes(bytes: [u8; 32]) -> Self {
        Self {
            signing: SigningKey::from_bytes(&bytes),
        }
    }

    pub fn from_hex(s: &str) -> Result<Self, IdentityError> {
        let raw = hex::decode(s.trim())
            .map_err(|e| IdentityError::InvalidSecretKey(format!("bad hex: {e}")))?;
        let arr: [u8; 32] = raw
            .try_into()
            .map_err(|_| IdentityError::InvalidSecretKey("expected 32 bytes".into()))?;
        Ok(Self::from_bytes(arr))
    }

    pub fn to_bytes(&self) -> [u8; 32] {
        self.signing.to_bytes()
    }

    pub fn secret_key_hex(&self) -> String {
        hex::encode(self.signing.to_bytes())
    }

    pub fn verifying_key(&self) -> VerifyingKey {
        self.signing.verifying_key()
    }

    pub fn public_key_bytes(&self) -> [u8; 32] {
        self.signing.verifying_key().to_bytes()
    }

    pub fn public_key_hex(&self) -> String {
        hex::encode(self.public_key_bytes())
    }

    pub fn principal_id(&self) -> String {
        principal_id_from_pubkey(&self.public_key_hex())
    }

    /// Domain-separated Ed25519 signature over `domain || blake3(payload)`.
    pub fn sign_domain(&self, domain: &[u8], payload: &[u8]) -> [u8; 64] {
        let digest = domain_digest(domain, payload);
        self.signing.sign(&digest).to_bytes()
    }

    pub fn sign_domain_hex(&self, domain: &[u8], payload: &[u8]) -> String {
        hex::encode(self.sign_domain(domain, payload))
    }

    /// Derive an X25519 static secret from this Ed25519 signing key per RFC 8032.
    pub fn to_x25519_secret(&self) -> x25519_dalek::StaticSecret {
        let mut hash = Sha512::digest(self.signing.to_bytes());
        let mut scalar = [0u8; 32];
        scalar.copy_from_slice(&hash[..32]);
        hash.zeroize();
        let secret = x25519_dalek::StaticSecret::from(scalar);
        scalar.zeroize();
        secret
    }

    pub fn to_x25519_public(&self) -> Result<x25519_dalek::PublicKey, IdentityError> {
        ed25519_pubkey_bytes_to_x25519(&self.public_key_bytes())
    }
}

pub fn domain_digest(domain: &[u8], payload: &[u8]) -> [u8; 32] {
    let payload_hash = blake3::hash(payload);
    let mut hasher = blake3::Hasher::new();
    hasher.update(domain);
    hasher.update(payload_hash.as_bytes());
    *hasher.finalize().as_bytes()
}

pub fn verify_domain_signature(
    pubkey_hex: &str,
    domain: &[u8],
    payload: &[u8],
    sig_bytes: &[u8],
) -> Result<(), IdentityError> {
    let pk_raw = hex::decode(pubkey_hex.trim())
        .map_err(|e| IdentityError::InvalidPublicKey(format!("bad hex: {e}")))?;
    let pk_arr: [u8; 32] = pk_raw
        .try_into()
        .map_err(|_| IdentityError::InvalidPublicKey("expected 32 bytes".into()))?;
    let vk = VerifyingKey::from_bytes(&pk_arr)
        .map_err(|e| IdentityError::InvalidPublicKey(e.to_string()))?;
    let sig_arr: [u8; 64] = sig_bytes
        .try_into()
        .map_err(|_| IdentityError::InvalidSignature("expected 64 bytes".into()))?;
    let sig = Signature::from_bytes(&sig_arr);
    let digest = domain_digest(domain, payload);
    vk.verify(&digest, &sig)
        .map_err(|e| IdentityError::InvalidSignature(e.to_string()))
}

pub fn verify_domain_signature_hex(
    pubkey_hex: &str,
    domain: &[u8],
    payload: &[u8],
    sig_hex: &str,
) -> Result<(), IdentityError> {
    let sig_raw = hex::decode(sig_hex.trim())
        .map_err(|e| IdentityError::InvalidSignature(format!("bad hex: {e}")))?;
    verify_domain_signature(pubkey_hex, domain, payload, &sig_raw)
}

pub fn ed25519_pubkey_hex_to_x25519(
    pubkey_hex: &str,
) -> Result<x25519_dalek::PublicKey, IdentityError> {
    let pk_raw = hex::decode(pubkey_hex.trim())
        .map_err(|e| IdentityError::InvalidPublicKey(format!("bad hex: {e}")))?;
    let pk_arr: [u8; 32] = pk_raw
        .try_into()
        .map_err(|_| IdentityError::InvalidPublicKey("expected 32 bytes".into()))?;
    ed25519_pubkey_bytes_to_x25519(&pk_arr)
}

pub fn ed25519_pubkey_bytes_to_x25519(
    pk_bytes: &[u8; 32],
) -> Result<x25519_dalek::PublicKey, IdentityError> {
    let compressed = CompressedEdwardsY(*pk_bytes);
    let ed_point = compressed
        .decompress()
        .ok_or_else(|| IdentityError::InvalidPublicKey("invalid edwards point".into()))?;
    let montgomery = ed_point.to_montgomery();
    Ok(x25519_dalek::PublicKey::from(montgomery.to_bytes()))
}

pub fn principal_id_from_pubkey(pubkey_hex: &str) -> String {
    format!("atlify-board:user:{}", pubkey_hex.to_ascii_lowercase())
}

pub fn pubkey_from_principal_id(principal_id: &str) -> Option<&str> {
    let rest = principal_id.strip_prefix("atlify-board:user:")?;
    if rest.len() == 64 && rest.bytes().all(|b| b.is_ascii_hexdigit()) {
        Some(rest)
    } else {
        None
    }
}

/// Cryptographic proof binding an old root identity key to a rotated new key.
/// Signed by BOTH keys so neither an attacker nor a compromised third party can forge a rotation.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct KeyRotationProof {
    pub version: u32,
    pub old_pubkey: String,
    pub new_pubkey: String,
    pub rotated_at_ms: u64,
    pub old_signature: String,
    pub new_signature: String,
}

impl KeyRotationProof {
    pub fn create(
        old_key: &IdentityKeypair,
        new_key: &IdentityKeypair,
        rotated_at_ms: u64,
    ) -> Result<Self, IdentityError> {
        let body = rotation_signing_bytes(
            1,
            &old_key.public_key_hex(),
            &new_key.public_key_hex(),
            rotated_at_ms,
        )?;
        let old_signature = old_key.sign_domain_hex(DOMAIN_ROTATION, &body);
        let new_signature = new_key.sign_domain_hex(DOMAIN_ROTATION, &body);
        Ok(Self {
            version: 1,
            old_pubkey: old_key.public_key_hex(),
            new_pubkey: new_key.public_key_hex(),
            rotated_at_ms,
            old_signature,
            new_signature,
        })
    }

    pub fn verify(&self) -> Result<(), IdentityError> {
        if self.version != 1 {
            return Err(IdentityError::InvalidSignature(
                "unsupported rotation version".into(),
            ));
        }
        if self.old_pubkey == self.new_pubkey {
            return Err(IdentityError::InvalidSignature(
                "rotation keys must differ".into(),
            ));
        }
        let body = rotation_signing_bytes(
            self.version,
            &self.old_pubkey,
            &self.new_pubkey,
            self.rotated_at_ms,
        )?;
        verify_domain_signature_hex(
            &self.old_pubkey,
            DOMAIN_ROTATION,
            &body,
            &self.old_signature,
        )?;
        verify_domain_signature_hex(
            &self.new_pubkey,
            DOMAIN_ROTATION,
            &body,
            &self.new_signature,
        )?;
        Ok(())
    }
}

fn rotation_signing_bytes(
    version: u32,
    old_pubkey: &str,
    new_pubkey: &str,
    rotated_at_ms: u64,
) -> Result<Vec<u8>, IdentityError> {
    let mut out = Vec::new();
    ciborium::into_writer(&(version, old_pubkey, new_pubkey, rotated_at_ms), &mut out)
        .map_err(|e| IdentityError::Serde(e.to_string()))?;
    Ok(out)
}
