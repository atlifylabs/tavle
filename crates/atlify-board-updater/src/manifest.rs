use std::collections::BTreeMap;

use anyhow::{Context, Result, bail};
use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use serde::{Deserialize, Serialize};

/// Domain separator for signed atlify-board release manifests.
pub const MANIFEST_SIGNING_DOMAIN: &[u8] = b"atlify-board:release-manifest:v1\0";

/// Pinned Ed25519 public key (hex) for official `kongeskog/atlify-board` GitHub Releases.
pub const DEFAULT_RELEASE_SIGNING_PUBKEY_HEX: &str =
    "dda23466c36f1b4c508e6ddca4ec8826f15498194068009a336aefa5f6549596";

/// Default signed manifest URL for the latest GitHub Release.
pub const DEFAULT_MANIFEST_URL: &str =
    "https://github.com/kongeskog/atlify-board/releases/latest/download/manifest.json";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ReleaseAsset {
    pub name: String,
    pub url: String,
    pub sha256: String,
    pub size: u64,
    /// One of `"macos-dmg"`, `"tar.gz"`, or `"zip"`.
    pub kind: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ReleaseManifest {
    pub version: String,
    pub tag: String,
    #[serde(default = "default_channel")]
    pub channel: String,
    #[serde(default = "default_rollout_percent")]
    pub rollout_percent: u8,
    #[serde(default = "default_min_protocol_version")]
    pub min_protocol_version: u8,
    #[serde(default)]
    pub published_at: String,
    pub assets: BTreeMap<String, ReleaseAsset>,
}

fn default_channel() -> String {
    "stable".into()
}

fn default_rollout_percent() -> u8 {
    100
}

fn default_min_protocol_version() -> u8 {
    1
}

/// Sign raw `manifest.json` bytes with a 32-byte hex Ed25519 seed, returning the 64-byte hex signature.
pub fn sign_manifest_bytes(manifest_bytes: &[u8], secret_seed_hex: &str) -> Result<String> {
    let seed_bytes = hex::decode(secret_seed_hex.trim())
        .context("invalid hex in Ed25519 release signing key")?;
    let seed: [u8; 32] = seed_bytes
        .try_into()
        .map_err(|_| anyhow::anyhow!("Ed25519 release signing key must be 32 bytes (64 hex)"))?;
    let signing_key = SigningKey::from_bytes(&seed);
    let mut msg = Vec::with_capacity(MANIFEST_SIGNING_DOMAIN.len() + manifest_bytes.len());
    msg.extend_from_slice(MANIFEST_SIGNING_DOMAIN);
    msg.extend_from_slice(manifest_bytes);
    let sig = signing_key.sign(&msg);
    Ok(hex::encode(sig.to_bytes()))
}

/// Verify an Ed25519 signature (`manifest.json.sig`) over raw `manifest.json` bytes.
pub fn verify_manifest_signature(
    manifest_bytes: &[u8],
    sig_hex: &str,
    pubkey_hex: &str,
) -> Result<()> {
    let pk_bytes =
        hex::decode(pubkey_hex.trim()).context("invalid hex in release signing public key")?;
    let pk_arr: [u8; 32] = pk_bytes
        .try_into()
        .map_err(|_| anyhow::anyhow!("release signing public key must be 32 bytes"))?;
    let verifying_key =
        VerifyingKey::from_bytes(&pk_arr).context("invalid Ed25519 release signing public key")?;

    let sig_bytes = hex::decode(sig_hex.trim()).context("invalid hex in manifest signature")?;
    let sig_arr: [u8; 64] = sig_bytes
        .try_into()
        .map_err(|_| anyhow::anyhow!("manifest signature must be 64 bytes"))?;
    let sig = Signature::from_bytes(&sig_arr);

    let mut msg = Vec::with_capacity(MANIFEST_SIGNING_DOMAIN.len() + manifest_bytes.len());
    msg.extend_from_slice(MANIFEST_SIGNING_DOMAIN);
    msg.extend_from_slice(manifest_bytes);

    verifying_key
        .verify(&msg, &sig)
        .map_err(|_| anyhow::anyhow!("Ed25519 signature verification failed for release manifest"))
}

/// Simple semantic version representation (`major.minor.patch[-pre]`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SemVer {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
    pub pre: Option<String>,
}

impl SemVer {
    pub fn parse(raw: &str) -> Result<Self> {
        let trimmed = raw.trim().trim_start_matches('v');
        let (core, pre) = match trimmed.split_once('-') {
            Some((c, p)) => (c, Some(p.to_string())),
            None => (trimmed, None),
        };
        let core = core.split('+').next().unwrap_or(core);
        let mut parts = core.split('.');
        let major = parts
            .next()
            .and_then(|s| s.parse::<u64>().ok())
            .ok_or_else(|| anyhow::anyhow!("invalid semver major: {raw}"))?;
        let minor = parts
            .next()
            .and_then(|s| s.parse::<u64>().ok())
            .ok_or_else(|| anyhow::anyhow!("invalid semver minor: {raw}"))?;
        let patch = parts
            .next()
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0);
        if parts.next().is_some() {
            bail!("invalid semver: {raw}");
        }
        Ok(Self {
            major,
            minor,
            patch,
            pre,
        })
    }
}

impl Ord for SemVer {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        (self.major, self.minor, self.patch)
            .cmp(&(other.major, other.minor, other.patch))
            .then_with(|| match (&self.pre, &other.pre) {
                (None, None) => std::cmp::Ordering::Equal,
                (None, Some(_)) => std::cmp::Ordering::Greater, // stable > pre-release
                (Some(_), None) => std::cmp::Ordering::Less,
                (Some(a), Some(b)) => a.cmp(b),
            })
    }
}

impl PartialOrd for SemVer {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

pub fn is_newer_version(current: &str, candidate: &str) -> Result<bool> {
    let cur = SemVer::parse(current)?;
    let cand = SemVer::parse(candidate)?;
    Ok(cand > cur)
}

/// Deterministic rollout bucket in `0..100` derived from `BLAKE3(node_seed || ":" || version)`.
pub fn rollout_bucket(node_seed: &str, version: &str) -> u8 {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"atlify-board:rollout:v1\0");
    hasher.update(node_seed.as_bytes());
    hasher.update(b":");
    hasher.update(version.as_bytes());
    let hash = hasher.finalize();
    let bytes = hash.as_bytes();
    let val = u16::from_be_bytes([bytes[0], bytes[1]]);
    (val % 100) as u8
}

pub fn is_eligible_for_rollout(node_seed: &str, version: &str, rollout_percent: u8) -> bool {
    if rollout_percent == 0 {
        return false;
    }
    if rollout_percent >= 100 {
        return true;
    }
    rollout_bucket(node_seed, version) < rollout_percent
}
