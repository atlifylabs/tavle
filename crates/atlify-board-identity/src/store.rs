use std::fs;
use std::path::{Path, PathBuf};

use argon2::Argon2;
use chacha20poly1305::{KeyInit, XChaCha20Poly1305, XNonce, aead::Aead};
use rand::{RngCore, rngs::OsRng};
use serde::{Deserialize, Serialize};
use zeroize::Zeroize;

use crate::delegation::DelegationGrant;
use crate::keys::{IdentityError, IdentityKeypair, KeyRotationProof};

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum IdentityKind {
    Human,
    Device,
    Agent,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedIdentityFile {
    version: u32,
    kind: IdentityKind,
    handle: String,
    public_key: String,
    secret_key_hex: Option<String>,
    encrypted_secret: Option<EncryptedSecretBlob>,
    iroh_secret_key_hex: String,
    delegation: Option<DelegationGrant>,
    rotations: Vec<KeyRotationProof>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct EncryptedSecretBlob {
    salt_hex: String,
    nonce_hex: String,
    ciphertext_hex: String,
}

#[derive(Debug, Clone)]
pub struct LocalIdentity {
    pub kind: IdentityKind,
    pub handle: String,
    pub keypair: IdentityKeypair,
    pub iroh_secret_key: [u8; 32],
    pub delegation: Option<DelegationGrant>,
    pub rotations: Vec<KeyRotationProof>,
    pub path: PathBuf,
}

impl LocalIdentity {
    pub fn principal_id(&self) -> String {
        if let Some(del) = &self.delegation {
            crate::keys::principal_id_from_pubkey(&del.principal_pubkey)
        } else {
            self.keypair.principal_id()
        }
    }

    pub fn principal_pubkey_hex(&self) -> String {
        if let Some(del) = &self.delegation {
            del.principal_pubkey.clone()
        } else {
            self.keypair.public_key_hex()
        }
    }

    pub fn iroh_secret_key(&self) -> iroh::SecretKey {
        iroh::SecretKey::from_bytes(&self.iroh_secret_key)
    }

    pub fn iroh_endpoint_id(&self) -> iroh::PublicKey {
        self.iroh_secret_key().public()
    }

    pub fn save(&self, passphrase: Option<&str>) -> Result<(), IdentityError> {
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
            set_dir_permissions(parent)?;
        }
        let (secret_key_hex, encrypted_secret) = match passphrase {
            Some(pass) => (
                None,
                Some(encrypt_with_passphrase(&self.keypair.to_bytes(), pass)?),
            ),
            None => (Some(self.keypair.secret_key_hex()), None),
        };
        let persisted = PersistedIdentityFile {
            version: 1,
            kind: self.kind,
            handle: self.handle.clone(),
            public_key: self.keypair.public_key_hex(),
            secret_key_hex,
            encrypted_secret,
            iroh_secret_key_hex: hex::encode(self.iroh_secret_key),
            delegation: self.delegation.clone(),
            rotations: self.rotations.clone(),
        };
        let json = serde_json::to_string_pretty(&persisted)
            .map_err(|e| IdentityError::Serde(e.to_string()))?;
        fs::write(&self.path, json)?;
        set_file_permissions(&self.path)?;
        Ok(())
    }

    /// Create a passphrase-encrypted portable backup bundle (`atb1_<base64url>`).
    pub fn export_backup(&self, passphrase: &str) -> Result<String, IdentityError> {
        #[derive(Serialize)]
        struct BackupPayload<'a> {
            version: u32,
            kind: IdentityKind,
            handle: &'a str,
            secret_key_hex: String,
            iroh_secret_key_hex: String,
            delegation: &'a Option<DelegationGrant>,
            rotations: &'a [KeyRotationProof],
        }
        let payload = BackupPayload {
            version: 1,
            kind: self.kind,
            handle: &self.handle,
            secret_key_hex: self.keypair.secret_key_hex(),
            iroh_secret_key_hex: hex::encode(self.iroh_secret_key),
            delegation: &self.delegation,
            rotations: &self.rotations,
        };
        let pt = serde_json::to_vec(&payload).map_err(|e| IdentityError::Serde(e.to_string()))?;
        let enc = encrypt_with_passphrase(&pt, passphrase)?;
        let mut cbor = Vec::new();
        ciborium::into_writer(&enc, &mut cbor).map_err(|e| IdentityError::Serde(e.to_string()))?;
        use base64::Engine;
        Ok(format!(
            "atb1_{}",
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(cbor)
        ))
    }

    /// Restore a local identity from a passphrase-encrypted backup bundle.
    pub fn restore_backup(
        bundle: &str,
        passphrase: &str,
        identity_path: &Path,
    ) -> Result<Self, IdentityError> {
        #[derive(Deserialize)]
        struct BackupPayload {
            version: u32,
            kind: IdentityKind,
            handle: String,
            secret_key_hex: String,
            iroh_secret_key_hex: String,
            delegation: Option<DelegationGrant>,
            rotations: Vec<KeyRotationProof>,
        }
        let raw = bundle
            .trim()
            .strip_prefix("atb1_")
            .ok_or_else(|| IdentityError::Crypto("invalid backup bundle prefix".into()))?;
        use base64::Engine;
        let cbor = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(raw)
            .map_err(|e| IdentityError::Crypto(format!("bad backup base64: {e}")))?;
        let enc: EncryptedSecretBlob = ciborium::from_reader(cbor.as_slice())
            .map_err(|e| IdentityError::Crypto(format!("bad backup cbor: {e}")))?;
        let pt = decrypt_with_passphrase(&enc, passphrase)?;
        let payload: BackupPayload = serde_json::from_slice(&pt)
            .map_err(|e| IdentityError::Serde(format!("bad backup payload: {e}")))?;
        if payload.version != 1 {
            return Err(IdentityError::Crypto("unsupported backup version".into()));
        }
        let keypair = IdentityKeypair::from_hex(&payload.secret_key_hex)?;
        let iroh_raw = hex::decode(&payload.iroh_secret_key_hex)
            .map_err(|e| IdentityError::InvalidSecretKey(e.to_string()))?;
        let iroh_secret_key: [u8; 32] = iroh_raw
            .try_into()
            .map_err(|_| IdentityError::InvalidSecretKey("bad iroh key length".into()))?;
        let id = Self {
            kind: payload.kind,
            handle: payload.handle,
            keypair,
            iroh_secret_key,
            delegation: payload.delegation,
            rotations: payload.rotations,
            path: resolve_identity_file(identity_path),
        };
        id.save(None)?;
        Ok(id)
    }

    /// Rotate the Ed25519 identity keypair, returning the dual-signed proof and persisting the new key.
    pub fn rotate(&mut self, rotated_at_ms: u64) -> Result<KeyRotationProof, IdentityError> {
        let new_key = IdentityKeypair::generate();
        let proof = KeyRotationProof::create(&self.keypair, &new_key, rotated_at_ms)?;
        self.keypair = new_key;
        self.rotations.push(proof.clone());
        self.save(None)?;
        Ok(proof)
    }
}

pub fn resolve_identity_file(path: &Path) -> PathBuf {
    if path.extension().and_then(|e| e.to_str()) == Some("json")
        || path.extension().and_then(|e| e.to_str()) == Some("key")
    {
        path.to_path_buf()
    } else {
        path.join("identity.json")
    }
}

pub fn load_or_create_identity(
    path: &Path,
    default_handle: &str,
    kind: IdentityKind,
    passphrase: Option<&str>,
) -> Result<LocalIdentity, IdentityError> {
    let file = resolve_identity_file(path);
    if file.exists() {
        let raw = fs::read_to_string(&file)?;
        let persisted: PersistedIdentityFile =
            serde_json::from_str(&raw).map_err(|e| IdentityError::Serde(e.to_string()))?;
        let keypair = if let Some(enc) = persisted.encrypted_secret {
            let pass = passphrase.ok_or_else(|| {
                IdentityError::Crypto("identity key is encrypted; passphrase required".into())
            })?;
            let pt = decrypt_with_passphrase(&enc, pass)?;
            let arr: [u8; 32] = pt
                .try_into()
                .map_err(|_| IdentityError::InvalidSecretKey("decrypted key wrong size".into()))?;
            IdentityKeypair::from_bytes(arr)
        } else if let Some(hex_str) = persisted.secret_key_hex {
            IdentityKeypair::from_hex(&hex_str)?
        } else {
            return Err(IdentityError::InvalidSecretKey(
                "identity file missing secret key".into(),
            ));
        };
        if keypair.public_key_hex() != persisted.public_key {
            return Err(IdentityError::InvalidSecretKey(
                "public key mismatch in identity file".into(),
            ));
        }
        let iroh_raw = hex::decode(&persisted.iroh_secret_key_hex)
            .map_err(|e| IdentityError::InvalidSecretKey(e.to_string()))?;
        let iroh_secret_key: [u8; 32] = iroh_raw
            .try_into()
            .map_err(|_| IdentityError::InvalidSecretKey("expected 32-byte iroh key".into()))?;
        return Ok(LocalIdentity {
            kind: persisted.kind,
            handle: persisted.handle,
            keypair,
            iroh_secret_key,
            delegation: persisted.delegation,
            rotations: persisted.rotations,
            path: file,
        });
    }

    let keypair = IdentityKeypair::generate();
    let mut iroh_secret_key = [0u8; 32];
    OsRng.fill_bytes(&mut iroh_secret_key);
    let sanitized_handle = sanitize_handle(default_handle);
    let identity = LocalIdentity {
        kind,
        handle: sanitized_handle,
        keypair,
        iroh_secret_key,
        delegation: None,
        rotations: Vec::new(),
        path: file,
    };
    identity.save(passphrase)?;
    Ok(identity)
}

pub fn sanitize_handle(raw: &str) -> String {
    let mut out = String::new();
    let mut last_dash = false;
    for ch in raw.to_ascii_lowercase().chars() {
        if ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '.' || ch == '_' || ch == '-' {
            out.push(ch);
            last_dash = false;
        } else if !last_dash && !out.is_empty() {
            out.push('-');
            last_dash = true;
        }
    }
    let trimmed = out
        .trim_matches(|c: char| !c.is_ascii_lowercase() && !c.is_ascii_digit())
        .chars()
        .take(64)
        .collect::<String>();
    if trimmed.is_empty() {
        "me".to_string()
    } else {
        trimmed
    }
}

fn encrypt_with_passphrase(
    plaintext: &[u8],
    passphrase: &str,
) -> Result<EncryptedSecretBlob, IdentityError> {
    let mut salt = [0u8; 16];
    let mut nonce = [0u8; 24];
    OsRng.fill_bytes(&mut salt);
    OsRng.fill_bytes(&mut nonce);
    let mut key = [0u8; 32];
    Argon2::default()
        .hash_password_into(passphrase.as_bytes(), &salt, &mut key)
        .map_err(|e| IdentityError::Crypto(format!("argon2 failed: {e}")))?;
    let cipher = XChaCha20Poly1305::new((&key).into());
    key.zeroize();
    let ct = cipher
        .encrypt(XNonce::from_slice(&nonce), plaintext)
        .map_err(|e| IdentityError::Crypto(format!("encrypt failed: {e}")))?;
    Ok(EncryptedSecretBlob {
        salt_hex: hex::encode(salt),
        nonce_hex: hex::encode(nonce),
        ciphertext_hex: hex::encode(ct),
    })
}

fn decrypt_with_passphrase(
    blob: &EncryptedSecretBlob,
    passphrase: &str,
) -> Result<Vec<u8>, IdentityError> {
    let salt = hex::decode(&blob.salt_hex)
        .map_err(|e| IdentityError::Crypto(format!("bad salt hex: {e}")))?;
    let nonce_raw = hex::decode(&blob.nonce_hex)
        .map_err(|e| IdentityError::Crypto(format!("bad nonce hex: {e}")))?;
    let nonce: [u8; 24] = nonce_raw
        .try_into()
        .map_err(|_| IdentityError::Crypto("expected 24-byte nonce".into()))?;
    let ct = hex::decode(&blob.ciphertext_hex)
        .map_err(|e| IdentityError::Crypto(format!("bad ciphertext hex: {e}")))?;
    let mut key = [0u8; 32];
    Argon2::default()
        .hash_password_into(passphrase.as_bytes(), &salt, &mut key)
        .map_err(|e| IdentityError::Crypto(format!("argon2 failed: {e}")))?;
    let cipher = XChaCha20Poly1305::new((&key).into());
    key.zeroize();
    cipher
        .decrypt(XNonce::from_slice(&nonce), ct.as_slice())
        .map_err(|_| IdentityError::Crypto("wrong passphrase or corrupted key backup".into()))
}

#[cfg(unix)]
fn set_file_permissions(path: &Path) -> Result<(), IdentityError> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    Ok(())
}

#[cfg(not(unix))]
fn set_file_permissions(_path: &Path) -> Result<(), IdentityError> {
    Ok(())
}

#[cfg(unix)]
fn set_dir_permissions(path: &Path) -> Result<(), IdentityError> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    Ok(())
}

#[cfg(not(unix))]
fn set_dir_permissions(_path: &Path) -> Result<(), IdentityError> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::{
        BoardKeyEpoch, decrypt_blob, decrypt_event, encrypt_blob, encrypt_event, open_sealed_key,
        seal_key_for_recipient,
    };
    use crate::delegation::{DelegationGrant, DelegationKind};
    use crate::ticket::{InviteTicket, PeerBootstrap};
    use std::collections::BTreeMap;

    #[test]
    fn identity_persistence_backup_and_rotation() {
        let dir = tempfile::tempdir().unwrap();
        let id =
            load_or_create_identity(dir.path(), "Alice Smith", IdentityKind::Human, None).unwrap();
        assert_eq!(id.handle, "alice-smith");
        let loaded =
            load_or_create_identity(dir.path(), "ignored", IdentityKind::Human, None).unwrap();
        assert_eq!(id.keypair.public_key_hex(), loaded.keypair.public_key_hex());
        assert_eq!(id.iroh_secret_key, loaded.iroh_secret_key);

        let backup = id.export_backup("hunter2-secret").unwrap();
        let restore_dir = tempfile::tempdir().unwrap();
        let restored =
            LocalIdentity::restore_backup(&backup, "hunter2-secret", restore_dir.path()).unwrap();
        assert_eq!(
            restored.keypair.public_key_hex(),
            id.keypair.public_key_hex()
        );
        assert!(LocalIdentity::restore_backup(&backup, "wrong-pass", restore_dir.path()).is_err());

        let mut mutable = restored;
        let old_pk = mutable.keypair.public_key_hex();
        let proof = mutable.rotate(1_700_000_000_000).unwrap();
        proof.verify().unwrap();
        assert_eq!(proof.old_pubkey, old_pk);
        assert_eq!(proof.new_pubkey, mutable.keypair.public_key_hex());
    }

    #[test]
    fn e2e_encryption_and_x25519_key_sealing() {
        let alice = IdentityKeypair::generate();
        let bob = IdentityKeypair::generate();
        let mallory = IdentityKeypair::generate();
        let board_key = BoardKeyEpoch::generate(1);

        let (nonce, ct) = encrypt_event(
            &board_key.secret,
            "brd_test",
            1,
            b"aad-meta",
            b"secret board event",
        )
        .unwrap();
        let pt = decrypt_event(&board_key.secret, "brd_test", 1, b"aad-meta", &nonce, &ct).unwrap();
        assert_eq!(pt, b"secret board event");
        assert!(
            decrypt_event(&board_key.secret, "brd_test", 1, b"wrong-aad", &nonce, &ct).is_err()
        );

        let sealed =
            seal_key_for_recipient(&bob.public_key_hex(), &board_key.secret, "brd_test", 2)
                .unwrap();
        let unsealed = open_sealed_key(&bob, &sealed, "brd_test", 2).unwrap();
        assert_eq!(unsealed, board_key.secret);
        assert!(open_sealed_key(&mallory, &sealed, "brd_test", 2).is_err());
        assert!(open_sealed_key(&alice, &sealed, "brd_test", 2).is_err());

        let (bkey, bnonce, bct) = encrypt_blob(b"attachment bytes").unwrap();
        assert_eq!(
            decrypt_blob(&bkey, &bnonce, &bct).unwrap(),
            b"attachment bytes"
        );
    }

    #[test]
    fn delegation_and_invite_ticket_roundtrip() {
        let alice = IdentityKeypair::generate();
        let claude = IdentityKeypair::generate();
        let mut can = BTreeMap::new();
        can.insert("engineering/".into(), vec!["read".into(), "post".into()]);

        let del = DelegationGrant::issue(
            &alice,
            "alice".into(),
            claude.public_key_hex(),
            DelegationKind::Agent,
            Some("claude".into()),
            Some("brd_eng".into()),
            can.clone(),
            1_000,
            Some(5_000),
        )
        .unwrap();
        let tok = del.encode_token().unwrap();
        let parsed = DelegationGrant::decode_token(&tok).unwrap();
        parsed.verify(2_000, Some("brd_eng")).unwrap();
        assert!(parsed.verify(6_000, Some("brd_eng")).is_err());
        assert!(parsed.verify(2_000, Some("brd_other")).is_err());

        let ticket = InviteTicket::create(
            &alice,
            "alice".into(),
            "brd_eng".into(),
            "engineering".into(),
            true,
            1,
            Some(hex::encode([7u8; 32])),
            can,
            None,
            vec![PeerBootstrap {
                endpoint_id: "node1".into(),
                relay_url: None,
                direct_addrs: vec!["127.0.0.1:12345".into()],
            }],
            1_000,
            Some(9_000),
        )
        .unwrap();
        let encoded = ticket.encode().unwrap();
        let decoded = InviteTicket::decode(&encoded).unwrap();
        decoded.verify(2_000, None).unwrap();
        assert!(decoded.verify(10_000, None).is_err());
    }
}
