use serde::{Deserialize, Serialize};
use thiserror::Error;

use atlify_board_identity::{
    BoardKeyEpoch, DelegationGrant, IdentityError, IdentityKeypair, decrypt_event, encrypt_event,
    keys::{DOMAIN_EVENT, verify_domain_signature_hex},
};

use crate::cbor::canonical_cbor_bytes;
use crate::hlc::HlcTimestamp;

pub const PROTOCOL_VERSION: u32 = 1;
pub const MAX_PARENTS: usize = 64;
pub const MAX_EVENT_BYTES: usize = 512 * 1024;

#[derive(Debug, Error)]
pub enum EventError {
    #[error("unsupported event version: {0}")]
    UnsupportedVersion(u32),
    #[error("invalid event id: expected {expected}, got {actual}")]
    IdMismatch { expected: String, actual: String },
    #[error("too many parents: {0}")]
    TooManyParents(usize),
    #[error("event exceeds maximum size")]
    TooLarge,
    #[error("serialization error: {0}")]
    Serde(String),
    #[error("identity or signature error: {0}")]
    Identity(#[from] IdentityError),
    #[error("unauthorized event: {0}")]
    Unauthorized(String),
    #[error("missing decryption key for epoch {0}")]
    MissingKey(u32),
}

/// Canonical unsigned event body that gets deterministic CBOR-encoded and signed.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct EventBody {
    pub version: u32,
    pub board: String,
    /// Ed25519 public key (hex) of the key that actually signed this event.
    pub author: String,
    /// Ed25519 public key (hex) of the delegating human/root principal (equals `author` when direct).
    pub principal: String,
    /// Optional agent/device profile path (e.g. "claude", "claude/812").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    /// Required when `author != principal`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delegation: Option<DelegationGrant>,
    /// Sorted, deduplicated causal parent event IDs.
    pub parents: Vec<String>,
    /// Per-author monotonic sequence number on this board.
    pub sequence: u64,
    /// Hybrid Logical Clock timestamp for causal + deterministic ordering.
    pub hlc: HlcTimestamp,
    /// Wall-clock timestamp in Unix epoch milliseconds.
    pub timestamp: u64,
    /// Event type name (e.g., "board.created", "message.posted", "task.claimed").
    #[serde(rename = "type")]
    pub event_type: String,
    /// Structured JSON-compatible event payload (deterministically canonicalized in CBOR).
    pub payload: serde_json::Value,
}

/// Immutable, signed, content-addressed atlify-board event.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SignedEvent {
    pub id: String,
    pub body: EventBody,
    /// 64-byte Ed25519 signature hex over `DOMAIN_EVENT || blake3(canonical_cbor(body))`.
    pub signature: String,
}

/// Wire format transmitted over gossip and `/atlify-board/sync/1`, and stored in blind replicas.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "envelope", rename_all = "lowercase")]
pub enum WireEnvelope {
    Plaintext {
        event: SignedEvent,
    },
    Encrypted {
        version: u32,
        board: String,
        event_id: String,
        parents: Vec<String>,
        key_epoch: u32,
        nonce: [u8; 24],
        ciphertext: Vec<u8>,
    },
}

impl SignedEvent {
    #[allow(clippy::too_many_arguments)]
    pub fn create_and_sign(
        signer: &IdentityKeypair,
        principal_pubkey: String,
        profile: Option<String>,
        delegation: Option<DelegationGrant>,
        board: String,
        mut parents: Vec<String>,
        sequence: u64,
        hlc: HlcTimestamp,
        timestamp: u64,
        event_type: impl Into<String>,
        payload: serde_json::Value,
    ) -> Result<Self, EventError> {
        parents.sort();
        parents.dedup();
        if parents.len() > MAX_PARENTS {
            return Err(EventError::TooManyParents(parents.len()));
        }
        let body = EventBody {
            version: PROTOCOL_VERSION,
            board,
            author: signer.public_key_hex(),
            principal: principal_pubkey.to_ascii_lowercase(),
            profile,
            delegation,
            parents,
            sequence,
            hlc,
            timestamp,
            event_type: event_type.into(),
            payload,
        };
        let body_cbor = canonical_cbor_bytes(&body).map_err(EventError::Serde)?;
        if body_cbor.len() > MAX_EVENT_BYTES {
            return Err(EventError::TooLarge);
        }
        let sig_bytes = signer.sign_domain(DOMAIN_EVENT, &body_cbor);
        let signature = hex::encode(sig_bytes);
        let id = compute_event_id(&body_cbor, &sig_bytes);
        Ok(Self {
            id,
            body,
            signature,
        })
    }

    pub fn canonical_body_bytes(&self) -> Result<Vec<u8>, EventError> {
        canonical_cbor_bytes(&self.body).map_err(EventError::Serde)
    }

    pub fn to_cbor_bytes(&self) -> Result<Vec<u8>, EventError> {
        canonical_cbor_bytes(self).map_err(EventError::Serde)
    }

    pub fn from_cbor_bytes(bytes: &[u8]) -> Result<Self, EventError> {
        if bytes.len() > MAX_EVENT_BYTES {
            return Err(EventError::TooLarge);
        }
        ciborium::from_reader(bytes).map_err(|e| EventError::Serde(e.to_string()))
    }

    /// Independently verifies structure, content-addressed ID, Ed25519 signature, and delegation.
    pub fn verify_cryptography(&self) -> Result<(), EventError> {
        if self.body.version != PROTOCOL_VERSION {
            return Err(EventError::UnsupportedVersion(self.body.version));
        }
        if self.body.parents.len() > MAX_PARENTS {
            return Err(EventError::TooManyParents(self.body.parents.len()));
        }
        let body_cbor = self.canonical_body_bytes()?;
        if body_cbor.len() > MAX_EVENT_BYTES {
            return Err(EventError::TooLarge);
        }
        let sig_bytes = hex::decode(&self.signature)
            .map_err(|e| EventError::Identity(IdentityError::InvalidSignature(e.to_string())))?;
        let sig_arr: [u8; 64] = sig_bytes.as_slice().try_into().map_err(|_| {
            EventError::Identity(IdentityError::InvalidSignature("expected 64 bytes".into()))
        })?;
        let expected_id = compute_event_id(&body_cbor, &sig_arr);
        if self.id != expected_id {
            return Err(EventError::IdMismatch {
                expected: expected_id,
                actual: self.id.clone(),
            });
        }

        verify_domain_signature_hex(&self.body.author, DOMAIN_EVENT, &body_cbor, &self.signature)?;

        if !self.body.author.eq_ignore_ascii_case(&self.body.principal) {
            let del = self.body.delegation.as_ref().ok_or_else(|| {
                EventError::Unauthorized(
                    "author differs from principal but no delegation grant is attached".into(),
                )
            })?;
            if !del.delegate_pubkey.eq_ignore_ascii_case(&self.body.author) {
                return Err(EventError::Unauthorized(
                    "delegation delegate_pubkey does not match event author".into(),
                ));
            }
            if !del
                .principal_pubkey
                .eq_ignore_ascii_case(&self.body.principal)
            {
                return Err(EventError::Unauthorized(
                    "delegation principal_pubkey does not match event principal".into(),
                ));
            }
            del.verify(self.body.timestamp, Some(&self.body.board))?;
        }
        Ok(())
    }

    /// Deterministic sort key for Kahn-heap topological linearization.
    pub fn order_key(&self) -> (u64, u32, &str) {
        (self.body.hlc.wall_ms, self.body.hlc.logical, &self.id)
    }

    /// Deterministic Vercel Board message ID (`msg_<32-hex>`) for `message.posted` events.
    pub fn message_id(&self) -> String {
        message_id_from_event_id(&self.id)
    }
}

impl WireEnvelope {
    pub fn event_id(&self) -> &str {
        match self {
            WireEnvelope::Plaintext { event } => &event.id,
            WireEnvelope::Encrypted { event_id, .. } => event_id,
        }
    }

    pub fn board_id(&self) -> &str {
        match self {
            WireEnvelope::Plaintext { event } => &event.body.board,
            WireEnvelope::Encrypted { board, .. } => board,
        }
    }

    pub fn parents(&self) -> &[String] {
        match self {
            WireEnvelope::Plaintext { event } => &event.body.parents,
            WireEnvelope::Encrypted { parents, .. } => parents,
        }
    }

    pub fn key_epoch(&self) -> u32 {
        match self {
            WireEnvelope::Plaintext { .. } => 0,
            WireEnvelope::Encrypted { key_epoch, .. } => *key_epoch,
        }
    }

    pub fn seal(
        event: &SignedEvent,
        board_key: Option<&BoardKeyEpoch>,
    ) -> Result<Self, EventError> {
        match board_key {
            None => Ok(WireEnvelope::Plaintext {
                event: event.clone(),
            }),
            Some(key) => {
                let aad = envelope_aad(
                    PROTOCOL_VERSION,
                    &event.body.board,
                    &event.id,
                    &event.body.parents,
                    key.epoch,
                )?;
                let pt = event.to_cbor_bytes()?;
                let (nonce, ciphertext) =
                    encrypt_event(&key.secret, &event.body.board, key.epoch, &aad, &pt)?;
                Ok(WireEnvelope::Encrypted {
                    version: PROTOCOL_VERSION,
                    board: event.body.board.clone(),
                    event_id: event.id.clone(),
                    parents: event.body.parents.clone(),
                    key_epoch: key.epoch,
                    nonce,
                    ciphertext,
                })
            }
        }
    }

    pub fn open<F>(&self, lookup_key: F) -> Result<SignedEvent, EventError>
    where
        F: Fn(u32) -> Option<[u8; 32]>,
    {
        match self {
            WireEnvelope::Plaintext { event } => {
                event.verify_cryptography()?;
                Ok(event.clone())
            }
            WireEnvelope::Encrypted {
                version,
                board,
                event_id,
                parents,
                key_epoch,
                nonce,
                ciphertext,
            } => {
                if *version != PROTOCOL_VERSION {
                    return Err(EventError::UnsupportedVersion(*version));
                }
                let secret = lookup_key(*key_epoch).ok_or(EventError::MissingKey(*key_epoch))?;
                let aad = envelope_aad(*version, board, event_id, parents, *key_epoch)?;
                let pt = decrypt_event(&secret, board, *key_epoch, &aad, nonce, ciphertext)?;
                let event = SignedEvent::from_cbor_bytes(&pt)?;
                if &event.id != event_id
                    || &event.body.board != board
                    || &event.body.parents != parents
                {
                    return Err(EventError::Unauthorized(
                        "envelope outer metadata does not match decrypted event".into(),
                    ));
                }
                event.verify_cryptography()?;
                Ok(event)
            }
        }
    }

    pub fn to_cbor_bytes(&self) -> Result<Vec<u8>, EventError> {
        canonical_cbor_bytes(self).map_err(EventError::Serde)
    }

    pub fn from_cbor_bytes(bytes: &[u8]) -> Result<Self, EventError> {
        ciborium::from_reader(bytes).map_err(|e| EventError::Serde(e.to_string()))
    }
}

fn envelope_aad(
    version: u32,
    board: &str,
    event_id: &str,
    parents: &[String],
    key_epoch: u32,
) -> Result<Vec<u8>, EventError> {
    canonical_cbor_bytes(&(version, board, event_id, parents, key_epoch)).map_err(EventError::Serde)
}

pub fn compute_event_id(body_cbor: &[u8], sig_bytes: &[u8; 64]) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"atlify-board:id:v1\0");
    hasher.update(body_cbor);
    hasher.update(sig_bytes);
    let digest = hasher.finalize();
    format!("ev_{}", digest.to_hex())
}

/// Maps `ev_<64-hex>` to `msg_<first-32-hex>` (36 chars; matches `@vercel/board` `Ref` & CLI ID parsing).
pub fn message_id_from_event_id(event_id: &str) -> String {
    let hex_part = event_id.strip_prefix("ev_").unwrap_or(event_id);
    let short = &hex_part[..hex_part.len().min(32)];
    format!("msg_{short}")
}

/// Maps a 32-byte BLAKE3 hash to a valid `@vercel/board` `AttachmentId` (`att_<uuid-formatted-16-bytes>`).
pub fn attachment_id_from_blake3(hash: &[u8; 32]) -> String {
    let h = hex::encode(&hash[..16]);
    format!(
        "att_{}-{}-{}-{}-{}",
        &h[0..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..32]
    )
}
