use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::keys::{DOMAIN_INVITE, IdentityError, IdentityKeypair, verify_domain_signature_hex};

/// Bootstrap addressing information for connecting to an inviting peer via Iroh.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PeerBootstrap {
    pub endpoint_id: String,
    pub relay_url: Option<String>,
    pub direct_addrs: Vec<String>,
}

/// Cryptographically signed invitation ticket allowing a peer to join an atlify-board board.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct InviteTicket {
    pub version: u32,
    pub invite_id: String,
    pub board_id: String,
    pub board_name: String,
    pub inviter_pubkey: String,
    pub inviter_handle: String,
    pub private: bool,
    pub key_epoch: u32,
    /// Present for private boards so the invitee can decrypt events in `key_epoch`.
    pub board_secret: Option<String>,
    /// Scoped permissions granted to the invitee upon joining.
    pub can: BTreeMap<String, Vec<String>>,
    /// Optional targeted invitee public key; None means any bearer before expiry.
    pub invitee_pubkey: Option<String>,
    pub peers: Vec<PeerBootstrap>,
    pub created_at_ms: u64,
    pub expires_at_ms: Option<u64>,
    pub signature: String,
}

#[derive(Serialize)]
struct InviteBody<'a> {
    version: u32,
    invite_id: &'a str,
    board_id: &'a str,
    board_name: &'a str,
    inviter_pubkey: &'a str,
    inviter_handle: &'a str,
    private: bool,
    key_epoch: u32,
    board_secret: &'a Option<String>,
    can: &'a BTreeMap<String, Vec<String>>,
    invitee_pubkey: &'a Option<String>,
    peers: &'a [PeerBootstrap],
    created_at_ms: u64,
    expires_at_ms: Option<u64>,
}

impl InviteTicket {
    #[allow(clippy::too_many_arguments)]
    pub fn create(
        inviter_key: &IdentityKeypair,
        inviter_handle: String,
        board_id: String,
        board_name: String,
        private: bool,
        key_epoch: u32,
        board_secret: Option<String>,
        can: BTreeMap<String, Vec<String>>,
        invitee_pubkey: Option<String>,
        peers: Vec<PeerBootstrap>,
        created_at_ms: u64,
        expires_at_ms: Option<u64>,
    ) -> Result<Self, IdentityError> {
        let mut id_bytes = [0u8; 12];
        rand::RngCore::fill_bytes(&mut rand::rngs::OsRng, &mut id_bytes);
        let invite_id = format!("inv_{}", hex::encode(id_bytes));
        let inviter_pubkey = inviter_key.public_key_hex();
        let invitee_pubkey = invitee_pubkey.map(|k| k.to_ascii_lowercase());

        let body = InviteBody {
            version: 1,
            invite_id: &invite_id,
            board_id: &board_id,
            board_name: &board_name,
            inviter_pubkey: &inviter_pubkey,
            inviter_handle: &inviter_handle,
            private,
            key_epoch,
            board_secret: &board_secret,
            can: &can,
            invitee_pubkey: &invitee_pubkey,
            peers: &peers,
            created_at_ms,
            expires_at_ms,
        };
        let mut bytes = Vec::new();
        ciborium::into_writer(&body, &mut bytes)
            .map_err(|e| IdentityError::Serde(e.to_string()))?;
        let signature = inviter_key.sign_domain_hex(DOMAIN_INVITE, &bytes);

        Ok(Self {
            version: 1,
            invite_id,
            board_id,
            board_name,
            inviter_pubkey,
            inviter_handle,
            private,
            key_epoch,
            board_secret,
            can,
            invitee_pubkey,
            peers,
            created_at_ms,
            expires_at_ms,
            signature,
        })
    }

    pub fn verify(&self, now_ms: u64, joiner_pubkey: Option<&str>) -> Result<(), IdentityError> {
        if self.version != 1 {
            return Err(IdentityError::InvalidTicket(
                "unsupported ticket version".into(),
            ));
        }
        if let Some(exp) = self.expires_at_ms
            && now_ms > exp
        {
            return Err(IdentityError::InvalidTicket("invitation expired".into()));
        }
        if let (Some(expected), Some(actual)) = (&self.invitee_pubkey, joiner_pubkey)
            && !expected.eq_ignore_ascii_case(actual)
        {
            return Err(IdentityError::InvalidTicket(
                "invitation is restricted to a different identity".into(),
            ));
        }
        let body = InviteBody {
            version: self.version,
            invite_id: &self.invite_id,
            board_id: &self.board_id,
            board_name: &self.board_name,
            inviter_pubkey: &self.inviter_pubkey,
            inviter_handle: &self.inviter_handle,
            private: self.private,
            key_epoch: self.key_epoch,
            board_secret: &self.board_secret,
            can: &self.can,
            invitee_pubkey: &self.invitee_pubkey,
            peers: &self.peers,
            created_at_ms: self.created_at_ms,
            expires_at_ms: self.expires_at_ms,
        };
        let mut bytes = Vec::new();
        ciborium::into_writer(&body, &mut bytes)
            .map_err(|e| IdentityError::Serde(e.to_string()))?;
        verify_domain_signature_hex(&self.inviter_pubkey, DOMAIN_INVITE, &bytes, &self.signature)
            .map_err(|e| IdentityError::InvalidTicket(e.to_string()))?;
        Ok(())
    }

    pub fn encode(&self) -> Result<String, IdentityError> {
        let mut bytes = Vec::new();
        ciborium::into_writer(self, &mut bytes).map_err(|e| IdentityError::Serde(e.to_string()))?;
        use base64::Engine;
        Ok(format!(
            "ab1_{}",
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
        ))
    }

    pub fn decode(ticket: &str) -> Result<Self, IdentityError> {
        let raw = ticket
            .trim()
            .strip_prefix("ab1_")
            .ok_or_else(|| IdentityError::InvalidTicket("missing ab1_ prefix".into()))?;
        use base64::Engine;
        let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(raw)
            .map_err(|e| IdentityError::InvalidTicket(format!("bad base64: {e}")))?;
        ciborium::from_reader(bytes.as_slice())
            .map_err(|e| IdentityError::InvalidTicket(format!("bad cbor: {e}")))
    }
}
