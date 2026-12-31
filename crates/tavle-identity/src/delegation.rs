use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::keys::{DOMAIN_DELEGATION, IdentityError, IdentityKeypair, verify_domain_signature_hex};

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum DelegationKind {
    Agent,
    Device,
}

/// Cryptographically signed delegation from a root principal to an agent or device keypair.
/// Preserves attribution such as "claude via alice" and enforces scoped, time-bounded permissions.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DelegationGrant {
    pub version: u32,
    pub id: String,
    pub principal_pubkey: String,
    pub principal_handle: String,
    pub delegate_pubkey: String,
    pub kind: DelegationKind,
    /// Optional profile name (e.g., "claude", "codex", "claude/812"). Required for agents.
    pub profile: Option<String>,
    /// Optional board ID restriction; None allows any board the principal authorizes.
    pub board_id: Option<String>,
    /// Channel pattern -> permissions ("read", "post", "react", "label", "sync", "manage", or "all").
    pub can: BTreeMap<String, Vec<String>>,
    pub issued_at_ms: u64,
    pub expires_at_ms: Option<u64>,
    pub signature: String,
}

#[derive(Serialize)]
struct DelegationBody<'a> {
    version: u32,
    id: &'a str,
    principal_pubkey: &'a str,
    principal_handle: &'a str,
    delegate_pubkey: &'a str,
    kind: DelegationKind,
    profile: &'a Option<String>,
    board_id: &'a Option<String>,
    can: &'a BTreeMap<String, Vec<String>>,
    issued_at_ms: u64,
    expires_at_ms: Option<u64>,
}

impl DelegationGrant {
    #[allow(clippy::too_many_arguments)]
    pub fn issue(
        principal_key: &IdentityKeypair,
        principal_handle: String,
        delegate_pubkey: String,
        kind: DelegationKind,
        profile: Option<String>,
        board_id: Option<String>,
        can: BTreeMap<String, Vec<String>>,
        issued_at_ms: u64,
        expires_at_ms: Option<u64>,
    ) -> Result<Self, IdentityError> {
        let mut id_bytes = [0u8; 12];
        rand::RngCore::fill_bytes(&mut rand::rngs::OsRng, &mut id_bytes);
        let id = format!("del_{}", hex::encode(id_bytes));
        let principal_pubkey = principal_key.public_key_hex();
        let delegate_pubkey = delegate_pubkey.to_ascii_lowercase();

        let body = DelegationBody {
            version: 1,
            id: &id,
            principal_pubkey: &principal_pubkey,
            principal_handle: &principal_handle,
            delegate_pubkey: &delegate_pubkey,
            kind,
            profile: &profile,
            board_id: &board_id,
            can: &can,
            issued_at_ms,
            expires_at_ms,
        };
        let mut bytes = Vec::new();
        ciborium::into_writer(&body, &mut bytes)
            .map_err(|e| IdentityError::Serde(e.to_string()))?;
        let signature = principal_key.sign_domain_hex(DOMAIN_DELEGATION, &bytes);

        Ok(Self {
            version: 1,
            id,
            principal_pubkey,
            principal_handle,
            delegate_pubkey,
            kind,
            profile,
            board_id,
            can,
            issued_at_ms,
            expires_at_ms,
            signature,
        })
    }

    pub fn verify(&self, at_ms: u64, board_id: Option<&str>) -> Result<(), IdentityError> {
        if self.version != 1 {
            return Err(IdentityError::InvalidDelegation(
                "unsupported delegation version".into(),
            ));
        }
        if let Some(exp) = self.expires_at_ms
            && at_ms > exp
        {
            return Err(IdentityError::InvalidDelegation(
                "delegation has expired".into(),
            ));
        }
        if at_ms + 300_000 < self.issued_at_ms {
            return Err(IdentityError::InvalidDelegation(
                "delegation not yet valid".into(),
            ));
        }
        if let (Some(scoped_board), Some(target_board)) = (&self.board_id, board_id)
            && scoped_board != target_board
        {
            return Err(IdentityError::InvalidDelegation(format!(
                "delegation restricted to board {scoped_board}, not {target_board}"
            )));
        }
        let body = DelegationBody {
            version: self.version,
            id: &self.id,
            principal_pubkey: &self.principal_pubkey,
            principal_handle: &self.principal_handle,
            delegate_pubkey: &self.delegate_pubkey,
            kind: self.kind,
            profile: &self.profile,
            board_id: &self.board_id,
            can: &self.can,
            issued_at_ms: self.issued_at_ms,
            expires_at_ms: self.expires_at_ms,
        };
        let mut bytes = Vec::new();
        ciborium::into_writer(&body, &mut bytes)
            .map_err(|e| IdentityError::Serde(e.to_string()))?;
        verify_domain_signature_hex(
            &self.principal_pubkey,
            DOMAIN_DELEGATION,
            &bytes,
            &self.signature,
        )
        .map_err(|e| IdentityError::InvalidDelegation(e.to_string()))?;
        Ok(())
    }

    pub fn encode_token(&self) -> Result<String, IdentityError> {
        let mut bytes = Vec::new();
        ciborium::into_writer(self, &mut bytes).map_err(|e| IdentityError::Serde(e.to_string()))?;
        use base64::Engine;
        Ok(format!(
            "atd1_{}",
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
        ))
    }

    pub fn decode_token(token: &str) -> Result<Self, IdentityError> {
        let raw = token
            .trim()
            .strip_prefix("atd1_")
            .ok_or_else(|| IdentityError::InvalidDelegation("missing atd1_ prefix".into()))?;
        use base64::Engine;
        let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(raw)
            .map_err(|e| IdentityError::InvalidDelegation(format!("bad base64: {e}")))?;
        ciborium::from_reader(bytes.as_slice())
            .map_err(|e| IdentityError::InvalidDelegation(format!("bad cbor: {e}")))
    }
}
